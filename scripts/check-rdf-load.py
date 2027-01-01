#!/usr/bin/env python3
"""Exercise opt-in dataset and literal handling on a disposable native profile.

No network beyond loopback. The caller supplies a binary, never a graph URL.
Requires the Python standard library only.
"""
import argparse
import json
from pathlib import Path
import runpy
import secrets
import tempfile
import time


Cell = runpy.run_path(str(Path(__file__).with_name("bench-rdf-pages.py")))["Cell"]
LOAD = "/api/rdf/load"
IMPORT = "/graphs/bench/imports/rdf"
INTEGER = "<http://www.w3.org/2001/XMLSchema#integer>"
EXACT = {"preserveGraphs": True, "rejectNormalizedLiterals": True}


def request(db, method, route, body=None, media="application/json", status=200):
    assert route.startswith("/") and not route.startswith("//")
    db.http.request(method, route, body, {
        "Content-Type": media, "Authorization": "Bearer " + db.token,
    })
    res = db.http.getresponse()
    raw = res.read()
    assert res.status == status, (method, route, res.status, raw[:250])
    return raw


def dataset(data, **options):
    return dict(graphId="bench", data=data, format="application/n-quads", **options)


def multipart(db, data, options, status=202):
    boundary = secrets.token_hex(12)
    body = [f'--{boundary}\r\nContent-Disposition: form-data; name="file"; filename="letters.nq"\r\n'
            'Content-Type: application/n-quads\r\n\r\n', data, '\r\n']
    for key, value in options:
        body.append(f'--{boundary}\r\nContent-Disposition: form-data; name="{key}"\r\n\r\n{value}\r\n')
    body.append(f'--{boundary}--\r\n')
    result = request(db, "POST", IMPORT, "".join(body).encode(),
                     "multipart/form-data; boundary=" + boundary, status)
    assert not list(db.root.glob('**/pending-uploads/*')), "completed multipart file left behind"
    if status == 202:
        job = json.loads(result)
        assert job["status"] == "succeeded", job
        result = json.loads(request(db, "GET", job["links"]["result"]))
        assert result["datasetMode"] and result["checkedLiterals"] == 1, result
        assert result["filename"] == "letters.nq" and result["quad_count"] == result["quadCount"]


def guide():
    text = (Path(__file__).resolve().parents[1] / "docs/rdf-datasets.md").read_text("utf-8")
    fields = text.split(chr(96) * 3)
    body = json.loads(fields[1].removeprefix("json"))
    assert body.pop("graphId") == "letters"
    assert fields[3].startswith("sparql")
    return dict(graphId="bench", **body), fields[3].removeprefix("sparql")


def verify(db):
    answer = db.query(guide()[1])[0]
    assert answer["rows"] == [{
        "report": "<urn:entry>", "source": "<urn:catalogue>", "mark": '"001"',
    }], answer
    for yes, pattern in [
        (True, 'GRAPH <urn:a> { <urn:s> <urn:p> "one" }'),
        (True, 'GRAPH <urn:b> { <urn:s> <urn:p> "one" }'),
        (True, '<urn:default> <urn:p> "only"'),
        (False, 'GRAPH ?g { <urn:default> <urn:p> ?value }'),
        (True, 'GRAPH <urn:a> { ?b <urn:label> "one" } GRAPH <urn:b> { ?b <urn:label> "two" }'),
        (True, 'GRAPH <urn:annotated> { <urn:r> <urn:reports> <<( <urn:s> <urn:p> "one" )>> }'),
        (False, 'GRAPH <urn:annotated> { <urn:s> <urn:p> "one" }'),
        (True, 'GRAPH <urn:upload> { <urn:upload> <urn:p> "001" }'),
        (True, 'GRAPH <urn:from-tool> { <urn:mcp> <urn:p> "001" }'),
        (True, 'GRAPH <urn:mnemosyne:local:graph:bench:user:rdf> { <urn:old> <urn:p> "single" }'),
        (False, 'GRAPH ?g { <urn:refused> <urn:p> ?v }'),
        (False, '<urn:refused> <urn:p> ?v'),
    ]:
        result = db.query("ASK { " + pattern + " }")[0]
        assert result["boolean"] is yes, (pattern, result)


def check(db, rows):
    db.create()
    before = dataset('<urn:old> <urn:p> "single" .')
    prior, _, _ = db.call(LOAD, before)
    assert prior["ok"] and sorted(prior) == ["ok", "quadCount"], prior
    refuse = '<urn:refused> <urn:p> "do not import" <urn:a> .\n'
    changed = f'<urn:refused> <urn:p> "001"^^{INTEGER} <urn:b> .'
    embedded = f'<urn:r> <urn:reports> <<( <urn:s> <urn:p> "001"^^{INTEGER} )>> <urn:b> .'
    reserved = '<urn:refused> <urn:p> "x" <urn:mnemosyne:local:graph:bench:projection:obs:raw> .'
    for data, extra, fragment in [
        (changed, EXACT, "quad 2"),
        (embedded, EXACT, "quad 2"),
        (reserved, EXACT, "reserved"),
        (changed, {**EXACT, "targetGraphIri": "urn:conflict"}, "targetGraphIri"),
    ]:
        raw = request(db, "POST", LOAD, json.dumps(dataset(refuse + data, **extra)), status=400)
        assert fragment.lower() in raw.decode().lower(), raw[:250]
    good = """<urn:s> <urn:p> "one" <urn:a> .
<urn:s> <urn:p> "one" <urn:b> .
<urn:default> <urn:p> "only" .
_:x <urn:label> "one" <urn:a> .
_:x <urn:label> "two" <urn:b> .
<urn:r> <urn:reports> <<( <urn:s> <urn:p> "one" )>> <urn:annotated> .
<urn:s> <urn:p> "one" <urn:a> .
"""
    receipt, _, _ = db.call(LOAD, dataset(good, **EXACT))
    assert receipt["datasetMode"] and receipt["checkedLiterals"] == 7, receipt
    assert receipt["quadCount"] == prior["quadCount"] + 6, (prior, receipt)
    multipart(db, refuse, [("preserveGraphs", "yes")], 400)
    multipart(db, refuse, [("preserveGraphs", "true"), ("preserveGraphs", "false")], 400)
    multipart(db, refuse, [("rejectNormalizedLiterals", "True")], 400)
    multipart(db, '<urn:upload> <urn:p> "001" <urn:upload> .',
              [("preserveGraphs", "true"), ("rejectNormalizedLiterals", "true")])
    tool = dict(name="rdf_load", arguments=dataset('<urn:mcp> <urn:p> "001" <urn:from-tool> .', **EXACT))
    response = db.call("/mcp", dict(jsonrpc="2.0", id=7, method="tools/call", params=tool))[0]["result"]
    assert not response.get("isError"), response
    receipt = response.get("structuredContent") or json.loads(response["content"][0]["text"])
    assert receipt["datasetMode"] and receipt["checkedLiterals"] == 1, receipt
    receipt, _, _ = db.call(LOAD, guide()[0])
    assert receipt["datasetMode"] and receipt["checkedLiterals"] == 3, receipt
    verify(db)
    if rows:
        # Use disjoint graphs for the two timed loads. Include HTTP, writing
        # and recount. These values are not query throughput.
        for guard in [False, True]:
            g = "checked" if guard else "unchecked"
            text = "".join(f'<urn:s{i}> <urn:p> "{i}"^^{INTEGER} <urn:{g}> .\n' for i in range(rows))
            start = time.monotonic()
            body = db.call(LOAD, dataset(text, preserveGraphs=True, rejectNormalizedLiterals=guard))[0]
            assert body.get("checkedLiterals") == (rows if guard else None)
            print(g, rows, "quads", round(1000 * (time.monotonic() - start)), "ms")
    print("Dataset, single-graph compatibility, atomic refusals, multipart and MCP verified")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--rows", type=int, default=0)
    opts = parser.parse_args()
    if not __debug__ or not 0 <= opts.rows <= 100_000:
        parser.error("enable assertions and use at most 100,000 timing rows")
    with tempfile.TemporaryDirectory(prefix="garden-rdf-load-") as folder:
        with Cell(Path(folder), opts.binary) as cell:
            check(cell, opts.rows)
        with Cell(Path(folder), opts.binary) as cell:
            verify(cell)
        print("Reopened profile retained all expected data and no refused input")
