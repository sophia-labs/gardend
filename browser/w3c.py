# /// script
# requires-python = ">=3.11"
# dependencies = ["pyoxigraph==0.5.9", "rdflib==7.6.0"]
# ///
"""Check the browser module's SELECT and ASK results against a pinned W3C checkout.

Run with uv, Node, a local copy of rdf-tests and the directory printed
by scripts/buildbox browser build. No Gardend process or HTTP server.
Exit nonzero on any difference, including known differences.
"""

import argparse
import importlib.util
import json
import subprocess
from decimal import Decimal, InvalidOperation, localcontext
from pathlib import Path

import pyoxigraph as ox

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location(
    "fixtures", HERE.parent / "scripts/w3c-rdf-pages.py"
)
fixtures = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fixtures)


def parse(result):
    return fixtures.solutions(
        ox.parse_query_results(json.dumps(result).encode(), ox.QueryResultsFormat.JSON)
    )


def numeric_diagnostic(result):
    """Secondary diagnostic only. Never feed this to the pass count.

    Keep the datatype and sign (including negative zero). Compare exact
    decimal strings without a float tolerance. This erases distinctions
    between source terms, so it must never be used to admit regressions.
    """
    if result[0] != "rows":
        return result

    def simplify(term):
        if not isinstance(term, ox.Literal) or term.datatype.value not in {
            "http://www.w3.org/2001/XMLSchema#" + name for name in ("decimal", "float", "double")
        }:
            return term
        try:
            number = Decimal(term.value)
        except InvalidOperation:
            return term
        if not number.is_finite():
            return term
        with localcontext() as context:
            context.prec = max(1, len(number.as_tuple().digits))
            return ox.Literal(str(number.normalize(context)), datatype=term.datatype)

    return "rows", result[1], [tuple(simplify(term) for term in row) for row in result[2]]


def run(root, browser, results):
    rev = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()
    changed = subprocess.check_output(["git", "status", "--porcelain", "--", "."], cwd=root)
    if rev != fixtures.REVISION or changed.strip():
        raise SystemExit(f"Expected a clean checkout of {fixtures.REVISION}")
    suites = fixtures.SUITES + fixtures.EXTENDED + fixtures.MORE
    cases = [case for suite in suites for case in fixtures.cases(root, suite)]
    # The browser does not return graphs. Drop only graph-result fixtures.
    questions = [c for c in cases if fixtures.published(root, c)[0] != "graph"]
    assert (len(cases), len(questions)) == (601, 579)
    assert len({c["name"] for c in questions}) == len(questions)
    answers = json.loads(
        subprocess.check_output(
            ["node", HERE / "w3c.mjs", browser], input=json.dumps(questions).encode()
        )
    )
    report = {}
    for case, answer in zip(questions, answers, strict=True):
        name = case["name"]
        expected = fixtures.published(root, case)
        ordered = fixtures.outer_order(case["query"])
        error = answer.get("error")
        agree = True
        numeric = False
        ok = False
        if error is None:
            pages = parse(answer["answer"])
            ok = fixtures.matches(case, expected, pages, ordered)
            if not ok:
                numeric = fixtures.matches(
                    case, numeric_diagnostic(expected), numeric_diagnostic(pages), ordered
                )
            if "whole" in answer:
                whole = parse(answer["whole"])
                # A REDUCED result may use different permissible multiplicities.
                if case["reduced"]:
                    agree = ok and fixtures.matches(case, expected, whole, ordered)
                else:
                    agree = fixtures.same_result(pages, whole, ordered)
        report[name] = dict(ok=ok, agree=agree, error=error, numeric_only=numeric)
        if not ok or not agree:
            reason = "published difference"
            if numeric:
                reason += " (numeric spellings)"
            print(name, error or ("whole/page disagreement" if not agree else reason))
    if results:
        with results.open("x") as output:
            json.dump(report, output, indent=2, sort_keys=True)
            output.write("\n")
    matches = sum(item["ok"] for item in report.values())
    inconsistent = sum(not item["agree"] for item in report.values())
    errors = sum(item["error"] is not None for item in report.values())
    print(f"{matches}/{len(questions)} published SELECT/ASK, {inconsistent} whole/page differences,"
          f" {errors} errors, {len(cases) - len(questions)} graph results outside the API")
    return matches == len(questions) and inconsistent == 0 and errors == 0


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("checkout", type=Path)
    parser.add_argument("browser", type=Path)
    parser.add_argument("--results", type=Path, help="Write a new JSON report")
    args = parser.parse_args()
    raise SystemExit(0 if run(args.checkout.resolve(strict=True), args.browser.resolve(strict=True),
                              args.results) else 1)
