#!/usr/bin/env python3
"""Compare authenticated HTTP page retrieval on a generated research graph.

No network service, account, installed profile or Python package required.
The only server used is the loopback child in a private temporary directory.
Build the server with scripts/buildbox build --release.
"""
import argparse
import hashlib
import http.client
import json
import os
from pathlib import Path
import resource
import secrets
import subprocess
import tempfile
import time
from urllib.parse import urlsplit


def ms(start):
    return round((time.perf_counter() - start) * 1000, 2)


class Cell:
    def __init__(self, root, binary, env=None):
        self.root = root
        self.binary = Path(binary).resolve(strict=True)
        self.token = secrets.token_hex(32)
        self.env = env or {}

    def __enter__(self):
        # A prior start in the same scratch directory leaves a manifest.
        manifest = self.root / "loopback.json"
        manifest.unlink(missing_ok=True)
        defaults = {k: os.environ[k] for k in ("PATH", "LANG", "TZ") if k in os.environ}
        environment = dict(defaults, **self.env, HOME=str(self.root),
                           TMPDIR=str(self.root), GARDEN_PROFILE_DIR=str(self.root),
                           GARDEN_NO_UPDATE_CHECK='1', GARDEN_LOOPBACK_HOST="127.0.0.1", GARDEN_LOOPBACK_PORT="0",
                           GARDEN_LOOPBACK_TOKEN=self.token)
        start = time.perf_counter()
        self.server = subprocess.Popen([self.binary], env=environment, cwd=self.root,
                                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            while time.perf_counter() - start < 90:
                if self.server.poll() is not None:
                    raise RuntimeError("gardend exited during startup")
                try:
                    info = json.loads(manifest.read_bytes())
                    url = urlsplit(info["apiUrl"])
                    if url.hostname != "127.0.0.1" or url.scheme != "http":
                        raise RuntimeError("expected a private loopback server")
                    self.port = url.port
                    self.http = http.client.HTTPConnection("127.0.0.1", self.port, timeout=150)
                    self.http.request("GET", "/health")
                    res = self.http.getresponse()
                    res.read()
                    if 200 <= res.status < 300:
                        self.ready = ms(start)
                        return self
                    self.http.close()
                except (FileNotFoundError, json.JSONDecodeError, ConnectionError):
                    pass
                time.sleep(0.05)
            raise RuntimeError("gardend failed to become ready")
        except BaseException:
            self.stop()
            raise

    def stop(self):
        if hasattr(self, "http"):
            self.http.close()
        self.server.terminate()
        try:
            self.server.wait(timeout=90)
        except subprocess.TimeoutExpired:
            self.server.kill()
            self.server.wait()
            raise

    def __exit__(self, *args):
        self.stop()

    def call(self, path, body):
        data = json.dumps(body, ensure_ascii=False).encode()
        start = time.perf_counter()
        self.http.request("POST", path, data, {
            "Authorization": "Bearer " + self.token, "Content-Type": "application/json",
        })
        res = self.http.getresponse()
        raw = res.read()
        duration = ms(start)
        if not 200 <= res.status < 300:
            raise RuntimeError(f"{res.status} {path} {raw[:250]!r}")
        result = json.loads(raw)
        if "error" in result:
            raise RuntimeError(str(result["error"])[:256])
        return result, duration, len(raw)

    def create(self):
        reply, _, _ = self.call("/mcp", dict(jsonrpc="2.0", id=1, method="tools/call",
                                  params=dict(name="create_graph", arguments=dict(
                                      graph_id="bench", title="Statement retrieval"))))
        if reply["result"].get("isError"):
            raise RuntimeError(reply["result"]["content"][0]["text"][:256])

    def update(self, update):
        return self.call("/api/sparql/update", dict(graphId="bench", update=update))[1]

    def query(self, query, page=10000, **more):
        return self.call("/api/sparql/query", dict(graphId="bench", query=query,
                                                  timeoutMs=110_000, maxRows=page, **more))


PREFIX = """PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
PREFIX prov: <http://www.w3.org/ns/prov#>
PREFIX b: <urn:bench:>
"""
G = "<urn:bench:g{}>"


def source_name(i):
    # Two of the seventeen catalogue names are also proof graphs when
    # --witnesses is set. The second proof only prints every fifth claim.
    return {0: "proof1", 1: "proof2"}.get(i % 17, f"w{i % 17}")


def inserts(n, graph_count, start=0, embedded=False):
    # Reifying a statement does not entail the triple. Every fourth
    # statement lacks an assertion in its own graph.
    for offset in range(start, start + n, 320):
        groups = {}
        for i in range(offset, min(offset + 320, start + n)):
            graph = G.format(i % graph_count)
            s = f"b:person{i // 10}"
            o = f"b:work{i % 301}"
            report = (f"rdf:reifies <<( {s} b:cites {o} )>>" if embedded else
                      f"a rdf:Statement ; rdf:subject {s} ; rdf:predicate b:cites ; rdf:object {o}")
            groups.setdefault(graph, []).append(
                f'b:r{i} {report} ; prov:wasDerivedFrom b:{source_name(i)} ; '
                f'rdfs:label "Leaf {i} · π"@en .\n'
                + (f"{s} b:cites {o} .\n" if i % 4 else ""))
        yield PREFIX + "INSERT DATA {\n" + "".join(
            "GRAPH " + graph + " {\n" + "".join(body) + "}\n"
            for graph, body in groups.items()) + "}"


def witness_data(opts):
    yield from inserts(opts.records, opts.graphs, embedded=opts.embedded)
    if not opts.witnesses:
        return
    for start in range(0, opts.records, 320):
        chunk = range(start, min(start + 320, opts.records))
        def triple(i):
            return f"b:person{i // 10} b:cites b:work{i % 301} .\n"
        first = "".join(triple(i) for i in chunk)
        second = "".join(triple(i) for i in chunk if i % 5 == 0)
        if second:
            second = "GRAPH b:proof2 {\n" + second + "}\n"
        yield PREFIX + "INSERT DATA { GRAPH b:proof1 {\n" + first + "}\n" + second + "}"


def witness_workloads(n, k, embedded):
    report = ("?r rdf:reifies <<( ?s ?p ?o )>>" if embedded else
              "?r a rdf:Statement ; rdf:subject ?s ; rdf:predicate ?p ; rdf:object ?o")
    rows = n + (n - (n + 3) // 4) + (n + 4) // 5
    body = "GRAPH ?g { " + report + " } GRAPH ?w { ?s ?p ?o }"
    attributed = "GRAPH ?g { " + report + " ; prov:wasDerivedFrom ?source }"
    verified = attributed + " GRAPH ?w { ?s ?p ?o }"
    cited_rows = sum(i % 17 == 0 or (i % 17 == 1 and i % 5 == 0) for i in range(n))
    cited = attributed + " GRAPH ?source { ?s ?p ?o }"
    # Every report occurs in proof1, every fifth in proof2, and three of
    # four in its own graph. Count only pairs that really occur.
    pairs = k + len({i % k for i in range(n) if i % 4}) + len({i % k for i in range(0, n, 5)})
    return {
        "attribution": (PREFIX + "SELECT ?g ?r ?s ?p ?o ?source { " + attributed + " }", n),
        "citedMatch": (PREFIX + "SELECT ?g ?r ?source ?o { " + cited + " }", cited_rows),
        "citedCount": (PREFIX + "SELECT (COUNT(*) AS ?n) { " + cited + " }", 1),
        "fixedProof": (PREFIX + "SELECT ?g ?r { " + body.replace("?w", "b:proof2") + " }", (n + 4) // 5),
        "sourceWitness": (PREFIX + "SELECT ?g ?w ?o ?source { " + verified + " }", rows),
        # One source can be cited repeatedly. DISTINCT on the report or
        # citation term differs from counting matches of the two graphs.
        "citedSources": (PREFIX + "SELECT ?g (COUNT(DISTINCT ?source) AS ?n) WHERE { " +
                         verified + " } GROUP BY ?g ORDER BY ?g", k),
        "distinctReports": (PREFIX + "SELECT ?w (COUNT(DISTINCT ?r) AS ?n) WHERE { " +
                            body + " } GROUP BY ?w ORDER BY ?w",
                            2 + len({i % k for i in range(n) if i % 4})),
        "sourceCount": (PREFIX + "SELECT (COUNT(?source) AS ?n) WHERE { " + verified + " }", 1),
        "witnesses": (PREFIX + "SELECT ?r ?g ?w ?s ?p ?o WHERE { " + body + " }", rows),
        "witnessNames": (PREFIX + "SELECT ?w WHERE { " + body + " }", rows),
        "witnessTotal": (PREFIX + "SELECT (COUNT(*) AS ?n) WHERE { " + body + " }", 1),
        "witnessCounts": (PREFIX + "SELECT ?g ?w (COUNT(?r) AS ?n) WHERE { " + body +
                          " } GROUP BY ?g ?w ORDER BY DESC(?n) ?g ?w", pairs),
    }


def workloads(n, k, embedded=False):
    graphs = " ".join(G.format(i) for i in range(k))
    values = f"VALUES ?g {{ {graphs} }}"
    nr = n // 2
    width = 3 if embedded else 6
    q = {
        "catalog": ("SELECT DISTINCT ?g WHERE { GRAPH ?g {} }", None),
        "one": (PREFIX + f"SELECT ?p ?o WHERE {{ GRAPH b:g{nr % k} {{ b:r{nr} ?p ?o }} }}", width),
        "star": (PREFIX + "SELECT ?g ?r ?s ?p ?o WHERE { GRAPH ?g { ?r a rdf:Statement ; rdf:subject ?s ; rdf:predicate ?p ; rdf:object ?o } }", n),
        "predicates": (PREFIX + "SELECT ?g ?r ?p WHERE { GRAPH ?g { ?r rdf:predicate ?p } }", n),
        "type": (PREFIX + "SELECT ?g ?r WHERE { GRAPH ?g { ?r a rdf:Statement } }", n),
        "typedVerified": (PREFIX + "SELECT ?g ?r ?s ?p ?o { GRAPH ?g { ?r a rdf:Statement ; rdf:subject ?s ; rdf:predicate ?p ; rdf:object ?o . ?s ?p ?o } }", n - (n+3)//4),
        "verified": (PREFIX + "SELECT ?g ?r ?s ?o WHERE { GRAPH ?g { ?r rdf:subject ?s ; rdf:predicate b:cites ; rdf:object ?o . ?s b:cites ?o } }", n - (n+3)//4),
        "single": (f"SELECT ?g ?s ?p ?o WHERE {{ VALUES ?g {{ {G.format(0)} }} GRAPH ?g {{ ?s ?p ?o }} }}",
                   sum(width + int(i % 4 != 0) for i in range(0,n,k))),
        "page": (f"SELECT ?g ?s ?p ?o WHERE {{ {values} GRAPH ?g {{ ?s ?p ?o }} }}", n * (width + 1) - (n+3)//4),
        "source": (PREFIX + "SELECT ?g ?r ?source { GRAPH ?g { ?r prov:wasDerivedFrom ?source } }", n),
        "missing": ("SELECT ?s WHERE { GRAPH <urn:bench:no> { ?s ?p ?o } }", 0),
    }

    # Explorer bounds its homepage facets to the first 25k matching rows.
    # Compare exact sets. Drop the sampling cap for larger workloads where
    # selecting an unordered prefix could legitimately change the counts.
    cap = " LIMIT 25000" if n * (width + 1) <= 25_000 else ""
    q["layers"] = (f"SELECT ?g (COUNT(*) AS ?n) {{ {values} GRAPH ?g {{ ?s ?p ?o }} }} "
                   "GROUP BY ?g ORDER BY DESC(?n) ?g", k)
    q["subjectsByGraph"] = (
        f"SELECT ?g (COUNT(DISTINCT ?s) AS ?n) {{ {values} GRAPH ?g {{ ?s ?p ?o }} }} "
        "GROUP BY ?g ORDER BY DESC(?n) ?g", k)
    q["facets"] = (PREFIX + "SELECT ?item (COUNT(DISTINCT ?s) AS ?n) WHERE { "
                   "{ SELECT ?item ?s WHERE { " + values + " GRAPH ?g { ?s ?item ?o . "
                   "FILTER(!isLiteral(?o) && ?item != rdf:type) FILTER(isIRI(?s)) } }" + cap +
                   " } } GROUP BY ?item ORDER BY DESC(?n) ?item LIMIT 60", None)
    if embedded:
        q["star"] = (PREFIX + "SELECT ?g ?r ?s ?p ?o WHERE { GRAPH ?g { ?r rdf:reifies <<( ?s ?p ?o )>> } }", n)
        q["typedVerified"] = (PREFIX + "SELECT ?g ?r ?s ?p ?o WHERE { GRAPH ?g { ?r rdf:reifies <<( ?s ?p ?o )>> . ?s ?p ?o } }", n - (n+3)//4)
        q["verified"] = (PREFIX + "SELECT ?g ?r ?s ?o WHERE { GRAPH ?g { ?r rdf:reifies <<( ?s b:cites ?o )>> . ?s b:cites ?o } }", n - (n+3)//4)
        q["terms"] = (PREFIX + "SELECT ?g ?r ?term WHERE { GRAPH ?g { ?r rdf:reifies ?term } }", n)
        del q["type"], q["predicates"]
    q["projected"] = (q["star"][0].replace("SELECT ?g ?r ?s ?p ?o", "SELECT ?p"), n)
    q["subjects"] = (q["page"][0].replace("SELECT ?g ?s ?p ?o", "SELECT ?s"), q["page"][1])
    return q


def measure(db, query, expected, page):
    totals, rows, size = [], [], 0
    options, variables = {}, None
    while True:
        reply, duration, nbytes = db.query(query, page, **options)
        assert reply["resultType"] == "solutions"
        if variables is None:
            variables = reply["variables"]
        assert variables == reply["variables"]
        assert len(reply["rows"]) <= page
        assert reply.get("offset", 0) == len(rows)
        totals.append(duration)
        size += nbytes
        rows.extend(reply["rows"])
        if not reply.get("next"):
            break
        assert len(reply["rows"]) == page
        assert options.get("cursor") != reply["next"]
        options["cursor"] = reply["next"]
    if expected is not None:
        assert len(rows) == expected, (len(rows), expected, query[:196])
    data = "\n".join(sorted(json.dumps(r, sort_keys=True) for r in rows))
    return dict(ms=round(sum(totals), 2), pages=totals, rows=len(rows), bytes=size,
                digest=hashlib.sha256(data.encode()).hexdigest(), vars=variables)


def refusal(db, query, token, expected):
    try:
        db.query(query, 2, cursor=token)
    except RuntimeError as error:
        assert expected in str(error).lower(), str(error)
        return
    raise AssertionError("an incompatible continuation was accepted")


def check_lifecycle(db, query):
    # Exercise a cursor whose graph ID, query and page size never change.
    first, _, _ = db.query(query, 2)
    token = first["next"]
    again, _, _ = db.query(query, 2)
    assert again["rows"] == first["rows"]
    refusal(db, query + " # different", token, "cursor")
    insert = "DATA { GRAPH <urn:bench:g0> { <urn:edit> <urn:seen> 42 } }"
    db.update("INSERT " + insert)
    refusal(db, query, token, "stale")
    db.update("DELETE " + insert)
    after, _, _ = db.query(query, 2)
    refusal(db, query, token, "stale")
    return after["next"]


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary")
    p.add_argument("--reference", help="Optional unmodified binary to measure first")
    p.add_argument("--records", type=int, default=2000)
    p.add_argument("--graphs", type=int, default=8)
    p.add_argument("--page", type=int, default=2500)
    p.add_argument("--repeats", type=int, default=3)
    p.add_argument("--modes", default="off,seek,local")
    p.add_argument("--preload", action="store_true",
                   help="Load and close the store before timing the first process, like the others")
    p.add_argument("--queries", help="Comma-separated query names")
    p.add_argument("--embedded", action="store_true", help="RDF 1.2 triple terms instead of rdf:Statement")
    p.add_argument("--witnesses", action="store_true", help="Assert reports in extra graphs and find all witnesses")
    p.add_argument("--restart", action="store_true")
    p.add_argument("--check-lifecycle", action="store_true")
    opts = p.parse_args()
    assert 1 <= opts.graphs <= opts.records and 0 < opts.page <= 50_000 and opts.repeats > 0
    modes = opts.modes.split(",")
    assert set(modes) <= {"off", "seek", "local"}
    runs = [(mode, opts.binary) for mode in modes]
    if opts.reference:
        runs.insert(0, ("reference", opts.reference))
    queries = workloads(opts.records, opts.graphs, embedded=opts.embedded)
    if opts.witnesses:
        queries.update(witness_workloads(opts.records, opts.graphs, opts.embedded))
    lifecycle = queries["page"][0]
    if opts.queries:
        queries = {q: queries[q] for q in opts.queries.split(",")}
    seen = {}
    with tempfile.TemporaryDirectory(prefix="gardend-rdf-") as root:
        token = None
        if opts.preload:
            with Cell(Path(root), runs[0][1]) as db:
                db.create()
                writes = [db.update(u) for u in witness_data(opts)]
                print(json.dumps(dict(mode="preload", ready=db.ready, load=round(sum(writes), 2),
                                      batches=len(writes))), flush=True)
        for run_id, (mode, binary) in enumerate(runs):
            for restart in range(1 + opts.restart):
                def report(**fields):
                    print(json.dumps(dict(mode=mode, restart=restart, embedded=opts.embedded, **fields),
                                     sort_keys=True), flush=True)
                t = time.perf_counter()
                cpu = resource.getrusage(resource.RUSAGE_CHILDREN)
                with Cell(Path(root), binary, {"GARDEN_RDF_PAGES": mode}) as db:
                    report(ready=db.ready, records=opts.records, graphs=opts.graphs)
                    if not opts.preload and not restart and not run_id:
                        db.create()
                        writes = [db.update(u) for u in witness_data(opts)]
                        report(load=round(sum(writes), 2), batches=len(writes))
                    if token:
                        refusal(db, lifecycle, token, "cursor")
                        report(rejectedPreviousProcessCursor=True)
                    for rep in range(opts.repeats):
                        for name, (query, count) in queries.items():
                            result = measure(db, query, count, opts.page)
                            signature = result["digest"], result["vars"]
                            if name != "catalog":
                                assert seen.setdefault(name, signature) == signature, (name, mode)
                            report(query=name, rep=rep, **result)
                    if opts.check_lifecycle:
                        token = check_lifecycle(db, lifecycle)
                        report(rejectedChangedQueryAndStaleCursors=True)
                end = resource.getrusage(resource.RUSAGE_CHILDREN)
                report(processWall=ms(t),
                       userMs=round(1000*(end.ru_utime - cpu.ru_utime), 2),
                       systemMs=round(1000*(end.ru_stime - cpu.ru_stime), 2))


if __name__ == "__main__":
    main()
