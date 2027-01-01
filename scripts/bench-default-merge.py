#!/usr/bin/env python3
"""Measure a SPARQL FROM merge without warming a full answer cache.

Every read visits a private temporary database. No live endpoint or account
is used. The expected bag comes from the generated triples, independent of
which binary runs first. Build binaries with scripts/buildbox build --release.
"""
import argparse
import json
from pathlib import Path
import runpy
import statistics
import tempfile

base = runpy.run_path(str(Path(__file__).with_name("bench-rdf-pages.py")))
PREFIX = base["PREFIX"]


def records(n):
    # proof1 has every claim, proof2 has one in five. A report also
    # asserts its claim locally unless the record number is 0 mod 4.
    yield from base["witness_data"](argparse.Namespace(
        records=n, graphs=32, embedded=False, witnesses=True))
    for start in range(0, n, 320):
        block = range(start, min(start + 320, n))

        def line(i):
            return f'b:r{i} b:page "Folio {i}"@en .\n'

        items = "".join(line(i) for i in block)
        copies = "".join(line(i) for i in block if i % 5 == 0)
        yield (PREFIX + "INSERT DATA { GRAPH b:pages1 {\n" + items +
               "} GRAPH b:pages2 {\n" + copies + "} }")


def cases(n):
    names = [base["G"].format(i) for i in range(32)]
    claims = ["b:proof1", "b:proof2"]
    pages = ["b:pages1", "b:pages2"]
    all_claims = {(f"<urn:bench:person{i // 10}>", f"<urn:bench:work{i % 301}>") for i in range(n)}
    only_reports = {(f"<urn:bench:person{i // 10}>", f"<urn:bench:work{i % 301}>")
                    for i in range(n) if i % 4}
    labels = {(f"<urn:bench:r{i}>", f'"Folio {i}"@en') for i in range(n)}
    assert len(all_claims) == n == len(labels)
    for label, graphs, predicate, expected in [
        ("pair", claims, "b:cites", all_claims),
        ("sparse", names[::4] + claims, "b:cites", all_claims),
        ("reports", names, "b:cites", only_reports),
        ("dense", names + claims, "b:cites", all_claims),
        ("proofs-first", claims + names, "b:cites", all_claims),
        ("literal-pair", pages, "b:page", labels),
        ("literal-sparse", names + pages, "b:page", labels),
    ]:
        sources = " ".join("FROM " + name for name in graphs)
        yield label, PREFIX + f"SELECT ?s ?o {sources} WHERE {{ ?s {predicate} ?o }}", expected


def measure(binary, label, args):
    with tempfile.TemporaryDirectory(prefix="garden-merge-") as directory:
        with base["Cell"](Path(directory), binary, {"GARDEN_RDF_PAGES": "off"}) as db:
            db.create()
            for update in records(args.records):
                db.update(update)
            for shape, query, expected in cases(args.records):
                times = []
                for _ in range(1 + args.repeats):
                    answer, duration, _ = db.query(query, 10_000)
                    assert answer["resultType"] == "solutions" and not answer.get("next")
                    assert set(answer["variables"]) == {"s", "o"}
                    rows = answer["rows"]
                    assert len(rows) == len(expected), (shape, len(rows), len(expected))
                    assert {(r["s"], r["o"]) for r in rows} == expected, shape
                    times.append(duration)
                print(json.dumps(dict(binary=label, records=args.records, shape=shape,
                                      rows=len(expected), first=times[0], samples=times[1:],
                                      median=statistics.median(times[1:]))), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("garden", type=Path)
    parser.add_argument("--reference", type=Path)
    parser.add_argument("--reverse", action="store_true")
    parser.add_argument("--records", type=int, default=4096)
    parser.add_argument("--repeats", type=int, default=3)
    args = parser.parse_args()
    if not __debug__ or not 32 <= args.records <= 8192 or args.repeats < 1:
        parser.error("enable assertions, choose 32–8192 records and at least one repeat")
    order = [(args.garden, "candidate")]
    if args.reference:
        order.insert(0, (args.reference, "reference"))
    for binary, label in (reversed(order) if args.reverse else order):
        measure(binary, label, args)
