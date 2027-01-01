#!/usr/bin/env python3
# /// script
# requires-python = ">=3.11"
# dependencies = ["pyoxigraph==0.5.9", "rdflib==7.6.0"]
# ///
"""Check selected W3C query manifests against the adapted engine and control.

Run with uv and a local checkout of w3c/rdf-tests. See docs/rdf-pages.md.
Tests remain in their licensed upstream repository. No external endpoint,
live profile, graph token or writes to a running Garden are involved.
"""
import argparse
from collections import Counter
from functools import lru_cache
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

import pyoxigraph as ox
import rdflib as rdf


REVISION = "dfc065739624865bf58f1aa608bfdbc8b0850345"
SUITES = ("sparql10/graph", "sparql11/bindings", "sparql12/eval-triple-terms")
EXTENDED = (
    "sparql10/algebra", "sparql10/ask", "sparql10/basic",
    "sparql10/bnode-coreference", "sparql10/bound", "sparql10/construct",
    "sparql10/dataset", "sparql10/distinct", "sparql10/optional",
    "sparql10/optional-filter", "sparql10/triple-match", "sparql11/aggregates",
    "sparql11/bind", "sparql11/construct", "sparql11/exists",
    "sparql11/grouping", "sparql11/negation", "sparql11/project-expression",
    "sparql11/property-path", "sparql11/subquery", "sparql12/grouping",
    "sparql12/expression", "sparql12/lang-basedir", "sparql12/codepoint-escapes",
)
MORE = (
    "sparql10/boolean-effective-value", "sparql10/cast", "sparql10/expr-builtin",
    "sparql10/expr-equals", "sparql10/expr-ops", "sparql10/i18n",
    "sparql10/open-world", "sparql10/reduced", "sparql10/regex",
    "sparql10/solution-seq", "sparql10/sort", "sparql10/type-promotion",
    "sparql11/cast", "sparql11/functions", "sparql11/json-res", "sparql12/rdf11",
)
EXTRA_SYNTAX = ("sparql11/syntax-fed", "sparql12/version")
SYNTAX = (
    *(f"sparql10/syntax-sparql{n}" for n in range(1, 6)),
    "sparql11/syntax-query", "sparql11/syntax-update-1", "sparql11/syntax-update-2",
    "sparql12/syntax", "sparql12/syntax-triple-terms-positive", "sparql12/syntax-triple-terms-negative",
)
BASE = "https://w3c.github.io/rdf-tests/sparql/"
MF = rdf.Namespace("http://www.w3.org/2001/sw/DataAccess/tests/test-manifest#")
QT = rdf.Namespace("http://www.w3.org/2001/sw/DataAccess/tests/test-query#")
RS = rdf.Namespace("http://www.w3.org/2001/sw/DataAccess/tests/result-set#")
rdf.NORMALIZE_LITERALS = False


def local(root, url):
    if not url.startswith(BASE):
        raise ValueError(f"expected a local W3C fixture: {url}")
    file = (root / url[len(BASE):]).resolve(strict=True)
    if not file.is_relative_to(root):
        raise ValueError("fixture path escapes the suite")
    return file


def grammar(root, suite):
    base = BASE + suite + "/manifest.ttl"
    manifest = rdf.Graph().parse(local(root, base), publicID=base)
    for test in manifest.items(next(manifest.objects(predicate=MF.entries))):
        kinds = [str(t).rsplit("#", 1)[-1] for t in manifest.objects(test, rdf.RDF.type)]
        [kind] = [k for k in kinds if re.fullmatch(r"(Positive|Negative)(Update)?SyntaxTest(11)?", k)]
        q = str(manifest.value(test, MF.action))
        yield dict(name=suite + "/" + test.split("#")[-1],
                   text=local(root, q).read_text(encoding="utf-8"), base=q,
                   update="Update" in kind, accept=kind.startswith("Positive"))


def cases(root, suite):
    base = BASE + suite + "/manifest.ttl"
    manifest = rdf.Graph().parse(local(root, base), publicID=base)
    for test in manifest.items(next(manifest.objects(predicate=MF.entries))):
        if (test, rdf.RDF.type, MF.QueryEvaluationTest) not in manifest:
            continue
        source = manifest.value(test, MF.action)
        q = str(manifest.value(source, QT.query))
        query = local(root, q).read_text(encoding="utf-8")
        if re.search(r"\bSERVICE\b", query, re.I):
            raise ValueError("network query outside the suite")
        data = []
        for predicate in (QT.data, QT.graphData):
            for document in manifest.objects(source, predicate):
                url = str(document)
                for quad in ox.parse(path=local(root, url), base_iri=url, rename_blank_nodes=True):
                    if predicate == QT.graphData:
                        quad = ox.Quad(quad.subject, quad.predicate, quad.object, ox.NamedNode(url))
                    data.append(str(quad) + " .\n")
        yield dict(name=suite + "/" + test.split("#")[-1],
                   query="BASE <" + q + ">\n" + query, data="".join(data),
                   expectation=str(manifest.value(test, MF.result)),
                   reduced=(test, MF.resultCardinality, MF.LaxCardinality) in manifest)


def solutions(answer):
    if isinstance(answer, ox.QueryBoolean):
        return ("boolean", bool(answer))
    if isinstance(answer, ox.QueryTriples):
        return triples(answer)
    names = sorted(v.value for v in answer.variables)
    return "rows", names, [tuple(row[v] for v in names) for row in answer]


def triples(graph):
    return "graph", [], list(dict.fromkeys((t.subject, t.predicate, t.object) for t in graph))


@lru_cache(maxsize=8192)
def term(text):
    if text is None:
        return None
    value, = ox.parse("<urn:s> <urn:p> " + text + " .", ox.RdfFormat.N_TRIPLES)
    return value.object


def published(root, case):
    url = case["expectation"]
    file = local(root, url)
    if file.suffix in {".srx", ".srj"}:
        return solutions(ox.parse_query_results(path=file))
    if re.search(r"\bCONSTRUCT\b", case["query"], re.I):
        return triples(ox.parse(path=file, base_iri=url))
    # The older DAWG vocab writes a SELECT result as a Turtle graph.
    graph = rdf.Graph().parse(file, publicID=url)
    result, = graph.subjects(rdf.RDF.type, RS.ResultSet)
    truth = graph.value(result, RS.boolean)
    if truth is not None:
        return "boolean", truth.toPython()
    names = sorted(map(str, graph.objects(result, RS.resultVariable)))
    rows = []
    # RDF graphs have no serialization order. The DAWG vocabulary
    # explicitly records the position of each ordered solution.
    solutions_in_graph = list(graph.objects(result, RS.solution))
    indices = {row: graph.value(row, RS["index"]) for row in solutions_in_graph}
    if any(index is not None for index in indices.values()):
        positions = {row: int(index) for row, index in indices.items()}
        assert len(set(positions.values())) == len(positions), url
        solutions_in_graph.sort(key=positions.__getitem__)
    for row in solutions_in_graph:
        by_name = {}
        for binding in graph.objects(row, RS.binding):
            v = str(graph.value(binding, RS.variable))
            item = graph.value(binding, RS.value)
            if isinstance(item, rdf.Literal):
                by_name[v] = ox.Literal(str(item), language=item.language,
                                        datatype=ox.NamedNode(str(item.datatype)) if item.datatype else None)
            else:
                by_name[v] = term(item.n3())
        rows.append(tuple(by_name.get(v) for v in names))
    return "rows", names, rows


def gardend(reply):
    if reply["resultType"] == "boolean":
        return "boolean", reply["boolean"]
    if reply["resultType"] == "graph":
        return triples(ox.parse(reply["graph"], ox.RdfFormat.N_TRIPLES))
    names = sorted(reply["variables"])
    return "rows", names, [tuple(term(row.get(v)) for v in names) for row in reply["rows"]]


def same_term(left, right, forward, back):
    if type(left) is not type(right):
        return False
    if isinstance(left, ox.BlankNode):
        return forward.setdefault(left, right) == right and back.setdefault(right, left) == left
    if isinstance(left, ox.Triple):
        return all(same_term(a, b, forward, back) for a, b in zip(left, right, strict=True))
    return left == right


def outer_order(query):
    # The pinned queries with ORDER BY use balanced plain braces. Ignore
    # an ORDER inside a subquery, even when its slice determines the bag.
    depth = 0
    for token in re.findall(r"[{}]|\bORDER\s+BY\b", query, flags=re.I):
        if token == "{":
            depth += 1
        elif token == "}":
            depth -= 1
        elif depth == 0:
            return True
    return False


def same_result(expected, got, ordered):
    if expected[:2] != got[:2]:
        return False
    if got[0] == "boolean":
        return True
    a, b = expected[2], got[2]
    if len(a) != len(b):
        return False
    fixed = ordered and got[0] == "rows"
    if (a == b if fixed else Counter(a) == Counter(b)):
        return True

    # A single blank-node bijection spans all rows and nested triples.
    # Consume each binding once, including duplicates and unbound positions.
    def match(i, remaining, forward, back):
        if not remaining:
            return True
        for j in range(1 if fixed else len(remaining)):
            f, r = forward.copy(), back.copy()
            if all(same_term(x, y, f, r) for x, y in zip(a[i], remaining[j], strict=True)):
                if match(i+1, remaining[:j] + remaining[j+1:], f, r):
                    return True
        return False
    return match(0, b, {}, {})


def matches(case, expected, reply, ordered):
    if not case["reduced"]:
        return same_result(expected, reply, ordered)
    # The two REDUCED fixtures specify the unreduced bag as an upper
    # bound. They contain only ground terms and do not specify an order.
    assert case["name"].startswith("sparql10/reduced/") and not ordered
    if expected[:2] != reply[:2] or expected[0] != "rows":
        return False
    permitted = Counter(expected[2])
    observed = Counter(reply[2])
    return observed.keys() == permitted.keys() and observed <= permitted


def normalized_fixture(expected):
    """The only allowed baseline difference is spelled out term by term.

    Project just the two spellings in this pinned manifest onto the forms
    emitted by this storage version. Never coerce a datatype, unbound
    position, graph name, or other numeric value, even within this case.
    """
    kind, variables, rows = expected
    def spelling(value):
        if isinstance(value, ox.Triple):
            return ox.Triple(*map(spelling, value))
        if isinstance(value, ox.Literal):
            pair = (value.datatype.value, value.value)
            if pair in {("http://www.w3.org/2001/XMLSchema#decimal", "123.0"),
                        ("http://www.w3.org/2001/XMLSchema#double", "123e0")}:
                return ox.Literal("123", datatype=value.datatype)
        return value
    return kind, variables, [tuple(map(spelling, row)) for row in rows]


def unmodified(case):
    store = ox.Store()
    store.load(case["data"], format=ox.RdfFormat.N_QUADS)
    return solutions(store.query(case["query"]))


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("checkout", type=Path)
    p.add_argument("--control-only", action="store_true")
    p.add_argument("--extended", action="store_true", help="Include 251 further query cases and extra grammar suites")
    p.add_argument("--expressions", action="store_true",
                   help="Include the extended suite and 261 more local query evaluations")
    p.add_argument("--syntax", action="store_true", help="Check parser acceptance as well as query answers")
    p.add_argument("--results", type=Path, help="Write a new JSON summary here")
    p.add_argument("--check-regressions", action="store_true",
                   help="Fail only on new differences. Still report every mismatch.")
    args = p.parse_args()
    if args.expressions:
        args.extended = True
    if args.check_regressions and (args.control_only or not args.syntax):
        p.error("--check-regressions requires --syntax and the Rust parser")
    if args.extended and args.check_regressions:
        p.error("--extended is exploratory and always strict")
    if not __debug__:
        p.error("checks require Python assertions")
    root = (args.checkout / "sparql").resolve(strict=True)
    revision = subprocess.check_output(["git", "-C", root, "rev-parse", "HEAD"], text=True).strip()
    if revision != REVISION:
        p.error("check out w3c/rdf-tests at " + REVISION)
    if args.syntax and args.control_only:
        p.error("syntax checking requires the Rust parser")
    queries = SUITES + (EXTENDED if args.extended else ()) + (MORE if args.expressions else ())
    grammar_suites = SYNTAX + EXTRA_SYNTAX if args.extended else SYNTAX
    suites = queries + grammar_suites if args.syntax else queries
    if subprocess.check_output(["git", "-C", root, "status", "--porcelain", "--", *suites]):
        p.error("test suites have local modifications")
    tests = [case for suite in queries for case in cases(root, suite)]
    if len(tests) != (601 if args.expressions else 340 if args.extended else 89):
        raise ValueError("unexpected manifest size")
    if len({case["name"] for case in tests}) != len(tests):
        raise ValueError("duplicate query test name")
    syntax = [case for suite in grammar_suites for case in grammar(root, suite)] if args.syntax else []
    if args.syntax and len(syntax) != (547 if args.extended else 535):
        raise ValueError("unexpected syntax manifest size")
    actual, parsed = {}, {}
    if not args.control_only:
        with tempfile.TemporaryDirectory(prefix="garden-w3c-") as temp:
            (Path(temp) / "queries.json").write_text(json.dumps(tests))
            (Path(temp) / "syntax.json").write_text(json.dumps(syntax))
            subprocess.run(
                ["scripts/buildbox", "test", "-p", "garden-engine", "rdf_pages::", "--",
                 "--include-ignored", "--test-threads=1"], check=True,
                cwd=Path(__file__).resolve().parents[1],
                env={**os.environ, "GARDEN_W3C_FIXTURE": temp},
            )
            actual = json.loads((Path(temp) / "answers.json").read_text())
            assert set(actual) == {case["name"] for case in tests}
            parsed = json.loads((Path(temp) / "parsed.json").read_text())
            assert len(parsed) == len(syntax)
    summary = {}
    for case in tests:
        key = case["name"]
        expected = published(root, case)
        record = {"kind": expected[0]}
        ordered = outer_order(case["query"])
        modes = ["upstream"] if not actual else ["upstream", "off", "local"]
        for i, mode in enumerate(modes):
            try:
                if mode == "upstream":
                    reply = unmodified(case)
                else:
                    data = actual[key]
                    if "error" in data:
                        raise ValueError(data["error"])
                    record["plan"] = data["plan"]
                    reply = gardend(data["answers"][i-1])
                ok = matches(case, expected, reply, ordered)
                if not ok and key == "sparql12/eval-triple-terms/op-2" and same_result(
                        normalized_fixture(expected), reply, ordered):
                    record.setdefault("known_lexical_difference", []).append(mode)
                    print(f"{key} {mode}: mismatch (decimal 123.0 and double 123e0 stored as 123)")
                elif not ok:
                    print(f"{key} {mode}: mismatch\n  expected {str(expected)[:275]}\n  observed {str(reply)[:275]}")
            except Exception as error:
                print(f"{key} {mode}: {error}")
                ok = False
            record[mode] = ok
        summary[key] = record
    grammar_report = {}
    for case in syntax:
        key = case["name"]
        ok = parsed[key] == case["accept"]
        grammar_report[key] = dict(positive=case["accept"], update=case["update"], matched=ok)
        if not ok:
            print(key, "expected", "acceptance" if case["accept"] else "rejection")
    if args.results:
        with args.results.open("x", encoding="utf-8") as out:
            json.dump({"revision": revision, "tests": summary, "syntax": grammar_report}, out, indent=2)
    for suite in queries:
        rows = [row for key, row in summary.items() if key.startswith(suite + "/")]
        print(suite, len(rows), " ".join(f"{m}={sum(r[m] for r in rows)}" for m in modes))
    if actual:
        print("plans", dict(Counter(r.get("plan", "error") for r in summary.values())))
    if grammar_report:
        for suite in grammar_suites:
            group = [v for k, v in grammar_report.items() if k.startswith(suite + "/")]
            print(suite, len(group), "matched", sum(v["matched"] for v in group))
    # An upstream failure should never cause a correct Garden answer to fail.
    judged = ["local", "off"] if actual else ["upstream"]
    bad = any(not row[m] and not (args.check_regressions and m in row.get("known_lexical_difference", []))
              for row in summary.values() for m in judged)
    if args.check_regressions:
        print("Checking for regressions only. Counts above and any JSON report remain strict.")
    raise SystemExit(int(bad or any(not row["matched"] for row in grammar_report.values())))


if __name__ == "__main__":
    main()
