#!/usr/bin/env python3
"""Run identical SPARQL Protocol reads on two disposable disk-backed stores.

Pass a garden executable, Java 21+ and an Apache Jena Fuseki 6.x release
jar explicitly. No downloads, live addresses, credentials, external SERVICEs
or pre-existing datasets. Timing covers the complete uncompressed HTTP
response. Check row bags after stopping the clock.
"""
import argparse
import contextlib
import hashlib
import http.client
import json
import os
from pathlib import Path
import runpy
import socket
import statistics
import subprocess
import tempfile
import time

work = runpy.run_path(str(Path(__file__).with_name("bench-rdf-pages.py")))
Cell, inserts, workloads = (work[k] for k in ("Cell", "inserts", "workloads"))
JSON = "application/sparql-results+json"


def command(root, argv, **options):
    env = dict(HOME=str(root), TMPDIR=str(root), PATH=os.environ.get("PATH", ""))
    return dict(args=argv, cwd=root, env=env, stdin=subprocess.DEVNULL,
                stderr=subprocess.STDOUT, **options)


def load_tdb(root, java, jar, data):
    # Bulk load locally. The HTTP listener will have updates disabled.
    trig = root / "input.trig"
    with trig.open("w", encoding="utf-8") as f:
        f.write(work["PREFIX"])
        for batch in data:
            f.write(batch.split("INSERT DATA {", 1)[1].rsplit("}", 1)[0])
    args = [*java, "-cp", jar, "tdb2.tdbloader", "--loader=basic", "--loc=tdb", trig]
    proc = subprocess.run(**command(root, args, stdout=subprocess.PIPE), timeout=300)
    if proc.returncode != 0:
        raise RuntimeError(proc.stdout.decode(errors="replace")[-1400:])


@contextlib.contextmanager
def fuseki(root, java, jar):
    with socket.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        port = reservation.getsockname()[1]
    args = [*java, "-jar", jar, "--localhost", "--tdb2", "--loc=tdb",
            "--port", str(port), "--ping", "--gzip=off", "/bench"]
    with (root / "server.log").open("wb") as log:
        server = subprocess.Popen(**command(root, args, stdout=log))
        try:
            until = time.monotonic() + 90
            while time.monotonic() < until and server.poll() is None:
                client = http.client.HTTPConnection("127.0.0.1", port, timeout=4)
                try:
                    client.request("GET", "/$/ping")
                    reply = client.getresponse()
                    reply.read()
                    if reply.status == 200 and server.poll() is None:
                        break
                except (OSError, http.client.HTTPException):
                    pass
                finally:
                    client.close()
                time.sleep(.15)
            else:
                raise RuntimeError((root / "server.log").read_text(errors="replace")[-1100:])
            yield port, "/bench/query", {}
        finally:
            if server.poll() is None:
                server.terminate()
                try:
                    server.wait(timeout=40)
                except subprocess.TimeoutExpired:
                    server.kill()
                    server.wait()
                    raise


@contextlib.contextmanager
def garden(root, binary, pages):
    with Cell(root, binary, {"GARDEN_RDF_PAGES": pages}) as db:
        yield db.port, "/api/rdf/bench/sparql", {"Authorization": "Bearer " + db.token}


def terms(term):
    if term is None:
        return ("unbound",)
    kind, value = term["type"], term["value"]
    if kind == "triple":
        return (kind, *[terms(value[k]) for k in ("subject", "predicate", "object")])
    if kind == "uri":
        return kind, value
    if kind in ("literal", "typed-literal"):
        lang = term.get("xml:lang", "")
        default = ("http://www.w3.org/1999/02/22-rdf-syntax-ns#langString" if lang
                   else "http://www.w3.org/2001/XMLSchema#string")
        return "literal", value, lang, term.get("datatype", default)
    raise ValueError("the generated workload has no blank nodes")


def signature(raw):
    answer = json.loads(raw)
    columns = answer["head"]["vars"]
    rows = answer["results"]["bindings"]
    if len(columns) != len(set(columns)) or any(set(row) - set(columns) for row in rows):
        raise ValueError("invalid solution variables")
    bound = sorted(tuple(terms(row.get(var)) for var in columns) for row in rows)
    digest = hashlib.sha256(json.dumps([columns, bound], ensure_ascii=False).encode()).hexdigest()
    return len(rows), digest


def queries(n, k, embedded, witnesses=False):
    table = workloads(n, k, embedded)
    graph_list = " ".join(work["G"].format(i) for i in range(k))
    table["catalog"] = (f"SELECT DISTINCT ?g WHERE {{ VALUES ?g {{ {graph_list} }} GRAPH ?g {{}} }}", k)
    # Allow the two servers to have different private/system graphs.
    inside = f"VALUES ?g {{ {graph_list} }}"
    table["first"] = (work["PREFIX"] + "SELECT ?g ?r { " + inside +
                      " GRAPH ?g { SELECT ?r { ?r prov:wasDerivedFrom ?w } ORDER BY ?r LIMIT 1 } }", k)
    # A sub-SELECT inside GRAPH is evaluated on each active graph.
    # The two engines may agree on the wrong answer. Check against the
    # generated inputs independently of implementation or physical order.
    table["firstString"] = (table["first"][0].replace("ORDER BY ?r", "ORDER BY STR(?r)"), k)
    table["localCount"] = (work["PREFIX"] + "SELECT ?g ?n { " + inside +
                           " GRAPH ?g { SELECT (COUNT(*) AS ?n) { ?r prov:wasDerivedFrom ?w } } }", k)
    table["zeros"] = (work["PREFIX"] + "SELECT ?g ?n { " + inside +
                      " GRAPH ?g { SELECT (COUNT(*) AS ?n) { ?r b:absent ?w } } }", k)
    # Only generated RDF terms occur in the selected joins. The physical
    # stores can have internal data outside that vocabulary.
    if witnesses:
        table.update(work["witness_workloads"](n, k, embedded))
        # The two proof sources overlap on one statement in five. The
        # FROM merge collapses those ground triples. GRAPH keeps all.
        default_sources = "FROM b:proof1 FROM b:proof2 "
        spo = "{ ?s b:cites ?o }"
        table["proofMerge"] = (work["PREFIX"] + "SELECT ?s ?o " + default_sources + spo, n)
        all_sources = " ".join("FROM " + work["G"].format(i) for i in range(k))
        table["allSources"] = (work["PREFIX"] + "SELECT ?s ?o " + all_sources +
                               " " + default_sources + spo, n)
        table["proofGraphs"] = (work["PREFIX"] +
                                "SELECT ?s ?o ?g FROM NAMED b:proof1 FROM NAMED b:proof2 " +
                                "{ GRAPH ?g " + spo + " }", n + (n + 4) // 5)
    return table


def report(**fields):
    print(json.dumps(fields, ensure_ascii=False), flush=True)


def check_graphs(raw, label, n, k):
    if label in ("citedMatch", "citedCount", "fixedProof"):
        bindings = json.loads(raw)["results"]["bindings"]
        # proof1 prints every claim. proof2 prints one in five. The first
        # report citing proof2 that actually appears there has index 35.
        citations = sorted([*range(0, n, 17), *range(35, n, 85)])
        if label == "citedCount":
            if len(bindings) != 1 or bindings[0].get("n", {}).get("value") != str(len(citations)):
                return f"expected {len(citations)} reports substantiated by their cited graph"
            return None
        fixed = label == "fixedProof"
        wanted = {f"urn:bench:r{i}": i for i in (range(0, n, 5) if fixed else citations)}
        for binding in bindings:
            name = binding.get("r", {}).get("value")
            i = wanted.pop(name, None)
            if i is None:
                return f"unexpected or repeated report {name}"
            expected = {"g": f"g{i % k}"}
            if not fixed:
                expected.update(source="proof1" if i % 17 == 0 else "proof2", o=f"work{i % 301}")
            for var, term in expected.items():
                if binding.get(var, {}).get("value") != "urn:bench:" + term:
                    return f"report {name} expected {var}={term}"
        return f"missing {len(wanted)} reports" if wanted else None
    if label not in ("first", "firstString", "localCount", "zeros"):
        return None
    rows = json.loads(raw)["results"]["bindings"]
    by_graph = {r.get("g", {}).get("value"): r for r in rows}
    if len(rows) != k or len(by_graph) != k:
        return "expected one row per graph"
    for j in range(k):
        graph = f"urn:bench:g{j}"
        row = by_graph.get(graph)
        if not row:
            return f"no answer for {graph}"
        members = range(j, n, k)
        if label in ("first", "firstString"):
            got = row.get("r", {}).get("value")
            candidates = [f"urn:bench:r{i}" for i in members]
            # SPARQL does not define a total order between IRIs. For
            # STR(?r), require the actual minimum in codepoint order.
            if got not in candidates:
                return f"{got} was never in {graph}"
            if label == "firstString" and got != min(candidates):
                return f"first in {graph}: expected {min(candidates)}, got {got}"
        else:
            got = row.get("n", {}).get("value")
            want = 0 if label == "zeros" else len(members)
            if got != str(want):
                return f"count in {graph}: expected {want}, got {got}"
    return None


def measure(endpoint, name, table, opts, observed, problems):
    port, path, auth = endpoint
    headers = {**auth, "Accept": JSON, "Content-Type": "application/sparql-query",
               "Accept-Encoding": "identity"}
    client = http.client.HTTPConnection("127.0.0.1", port, timeout=120)
    try:
        for label, (query, count) in table.items():
            body = query.encode()
            times = []
            reason = None
            for i in range(opts.repeats + 1):
                start = time.perf_counter_ns()
                client.request("POST", path, body, headers)
                reply = client.getresponse()
                raw = reply.read()
                times.append(round((time.perf_counter_ns() - start) / 1e6, 3))
                if reply.status != 200 or reply.getheader("Content-Type", "").split(";")[0] != JSON:
                    raise ValueError((name, label, reply.status, raw[:220]))
                rows, digest = signature(raw)
                reason = check_graphs(raw, label, opts.records, opts.graphs)
                if count is not None and rows != count:
                    reason = f"expected {count} rows, got {rows}"
                if reason is None and observed.setdefault(label, digest) != digest:
                    reason = "solution multiset differs"
                if reason:
                    problems.add(label)
                    report(server=name, query=label, error=reason, repetition=i)
                    break
            if label in problems:
                continue
            report(server=name, query=label, rows=rows, bytes=len(raw), sha256=digest,
                   first_ms=times[0], median_ms=statistics.median(times[1:]), repeated_ms=times[1:])
    finally:
        client.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("garden", type=Path)
    parser.add_argument("java", type=Path)
    parser.add_argument("fuseki", type=Path)
    parser.add_argument("--records", type=int, default=4096)
    parser.add_argument("--graphs", type=int, default=32)
    parser.add_argument("--repeats", type=int, default=5)
    parser.add_argument("--embedded", action="store_true")
    parser.add_argument("--reverse", action="store_true")
    parser.add_argument("--pages", choices=["off", "seek", "local"], default="local",
                        help="Set GARDEN_RDF_PAGES during reads")
    parser.add_argument("--witnesses", action="store_true",
                        help="Add two overlapping sources, joins and FROM queries")
    parser.add_argument("--queries", help="Comma-separated subset in measurement order")
    opts = parser.parse_args()
    if not 1 <= opts.graphs <= min(opts.records, 256) or not 1 <= opts.records <= 4096 or opts.repeats < 1:
        parser.error("Use 1–4096 records and at most 256 populated graphs")
    jar = opts.fuseki.resolve(strict=True)
    java = [opts.java.resolve(strict=True), "-Xms64m", "-Xmx512m", "-Dfile.encoding=UTF-8"]
    binary = opts.garden.resolve(strict=True)
    table = queries(opts.records, opts.graphs, opts.embedded, opts.witnesses)
    selection = opts.queries.split(",") if opts.queries else list(table)
    chosen = {label: table[label] for label in selection}
    order = ["fuseki", "garden"] if not opts.reverse else ["garden", "fuseki"]
    report(records=opts.records, graphs=opts.graphs, embedded=opts.embedded,
           repeats=opts.repeats, order=order, witnesses=opts.witnesses, pages=opts.pages)
    with tempfile.TemporaryDirectory(prefix="rdf-compare-") as tmp:
        root = Path(tmp)
        jena, cell = root / "fuseki", root / "garden"
        jena.mkdir()
        cell.mkdir()
        batches = list(work["witness_data"](opts))
        load_tdb(jena, java, jar, batches)
        with Cell(cell, binary) as db:
            db.create()
            for update in batches:
                db.update(update)
        signatures = {}
        problems = set()
        for name in order:
            start = time.perf_counter_ns()
            with (fuseki(jena, java, jar) if name == "fuseki" else garden(cell, binary, opts.pages)) as endpoint:
                report(server=name, ready_ms=round((time.perf_counter_ns() - start) / 1e6, 3))
                measure(endpoint, name, chosen, opts, signatures, problems)
        # A result printed before its comparison partner ran may now be
        # ineligible too. Only matched queries contribute comparable times.
        report(compared=len(chosen) - len(problems), rejected=sorted(problems), ok=not problems)
        if problems:
            raise SystemExit(1)


if __name__ == "__main__":
    main()
