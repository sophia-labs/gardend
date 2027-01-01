#!/usr/bin/env python3
# /// script
# requires-python = ">=3.11"
# dependencies = ["rdflib==7.6.0", "SPARQLWrapper==2.0.0"]
# ///
"""SPARQL Protocol query tests over real local HTTP, with a disposable profile.

Pass a release build and the pinned W3C rdf-tests checkout. No live URL,
user token, graph, client configuration, or update manifest is accepted.
"""
import argparse
from email import policy
from email.parser import BytesParser
import http.client
import json
from pathlib import Path
import re
import runpy
import subprocess
import tempfile
from urllib.parse import unquote_plus, urlencode

import rdflib as rdf
from rdflib.compare import isomorphic
from rdflib.plugins.stores.sparqlstore import SPARQLStore
import SPARQLWrapper as sw

Cell = runpy.run_path(str(Path(__file__).with_name("bench-rdf-pages.py")))["Cell"]
REVISION = "dfc065739624865bf58f1aa608bfdbc8b0850345"
MF = rdf.Namespace("http://www.w3.org/2001/sw/DataAccess/tests/test-manifest#")
UT = rdf.Namespace("http://www.w3.org/2009/sparql/tests/test-update#")
HTTP = rdf.Namespace("http://www.w3.org/2011/http#")
CNT = rdf.Namespace("http://www.w3.org/2011/content#")
PATH = "/api/rdf/{}/sparql"
JSON = "application/sparql-results+json"
DIRECT = "application/sparql-query"


def fixture_checkout(checkout):
    root = checkout.resolve(strict=True)
    folder = "sparql/sparql11/protocol"
    paths = [folder, "sparql/sparql11/graph-store-protocol", "sparql/sparql11/service-description"]
    revision = subprocess.check_output(["git", "-C", root, "rev-parse", "HEAD"], text=True).strip()
    if revision != REVISION or subprocess.check_output(
            ["git", "-C", root, "status", "--porcelain", "--", *paths]):
        raise ValueError("use a clean W3C rdf-tests checkout of " + REVISION)
    return (root / folder).resolve(strict=True)


def fixtures(root):
    mf = rdf.Graph().parse(root / "manifest.ttl", format="turtle")
    for test in mf.items(next(mf.objects(predicate=MF.entries))):
        name = test.rsplit("#", 1)[-1]
        if name.startswith(("update_", "bad_update", "bad_multiple_updates")):
            continue
        assert name.startswith(("query_", "bad_query", "bad_multiple_queries")), name
        assert (test, rdf.RDF.type, MF.ProtocolTest) in mf
        dataset = []
        for source in mf.objects(test, UT.graphData):
            iri = str(mf.value(source, rdf.RDFS.label))
            uri = mf.value(source, UT.graph)
            path, = [p for p in root.glob("data?.nt") if p.as_uri() == str(uri)]
            assert path.resolve().parent == root and re.fullmatch(r"https?://[A-Za-z0-9./-]+", iri)
            dataset.append(f"GRAPH <{iri}> {{ {path.read_text(encoding='utf-8')} }}")
        action = mf.value(test, MF.action)
        request, = list(mf.items(mf.value(action, HTTP.requests)))
        method = str(mf.value(request, HTTP.methodName))
        path = str(mf.value(request, HTTP.absolutePath))
        assert path.startswith("/sparql/") and path[8:9] in ("", "?")
        headers = {}
        header_list = mf.value(request, HTTP.headers)
        for header in mf.items(header_list) if header_list else []:
            k = str(mf.value(header, HTTP.fieldName))
            assert k.lower() in ("content-type", "accept")
            headers[k] = str(mf.value(header, HTTP.fieldValue))
        body = mf.value(request, HTTP.body)
        data = None
        if body is not None:
            encoding = str(mf.value(body, CNT.characterEncoding))
            assert encoding in ("UTF-8", "UTF-16")
            data = str(mf.value(body, CNT.chars)).encode(encoding)
        expected = mf.value(request, HTTP.resp)
        codes = {int(str(code)[-3]) for code in mf.objects(expected, MF.expectedStatusClass)}
        family = mf.value(expected, MF.expectedFormat)
        value = mf.value(expected, MF.expectedBoolean)
        yield (name, tuple(sorted(dataset)), method, path[8:], headers, data,
               codes, str(family) if family is not None else None,
               value.toPython() if value is not None else None)


def create(db, graph, data=()):
    args = {"graph_id": graph, "title": "SPARQL Protocol checks"}
    result, _, _ = db.call("/mcp", dict(jsonrpc="2.0", id=1, method="tools/call",
                                  params=dict(name="create_graph", arguments=args)))
    assert not result["result"].get("isError"), graph
    if data:
        db.call("/api/sparql/update", {"graphId": graph, "update": "INSERT DATA { " + " ".join(data) + " }"})


def call(db, method, path, headers=None, body=None, token=None):
    auth = {"Authorization": "Bearer " + (db.token if token is None else token)} if token != "" else {}
    client = http.client.HTTPConnection("127.0.0.1", db.port, timeout=100)
    try:
        client.request(method, path, body, {**auth, **(headers or {})})
        answer = client.getresponse()
        content = answer.read()
        if answer.status == 200:
            assert "no-store" in answer.getheader("Cache-Control", "")
            assert "accept" in answer.getheader("Vary", "").lower()
            assert answer.getheader("X-Content-Type-Options") == "nosniff"
        return answer.status, answer.getheader("Content-Type", "").split(";")[0], content
    finally:
        client.close()


def protocol(db, cases):
    stores = {}
    errors = []
    for name, dataset, method, suffix, headers, data, codes, family, value in cases:
        if dataset not in stores:
            target = f"protocol-{len(stores)}"
            create(db, target, dataset)
            stores[dataset] = target
        route = PATH.format(stores[dataset]) + suffix
        status, mime, raw = call(db, method, route, headers, data)
        try:
            assert status // 100 in codes, f"expected {codes}, received {status}"
            if family == "RDF":
                assert mime == "application/n-triples"
                graph = rdf.Graph().parse(data=raw, format="nt")
                if name == "query_content_type_construct":
                    base = f"http://127.0.0.1:{db.port}" + PATH.format(stores[dataset]).rsplit("/", 1)[0]
                    expected = (rdf.URIRef(base + "/s"), rdf.URIRef(base + "/p"), rdf.Literal(1))
                    assert list(graph) == [expected], list(graph)
            elif family:
                assert mime == JSON
                result = json.loads(raw)
                if family == "boolean":
                    assert isinstance(result["boolean"], bool)
                    if value is not None:
                        assert result["boolean"] is value, result["boolean"]
                else:
                    assert family == "tabular" and isinstance(result["results"]["bindings"], list)
            else:
                assert status >= 400
            print(f"PASS {name} {status} {mime}")
        except (AssertionError, ValueError, KeyError) as error:
            errors.append(name)
            print(f"FAIL {name} {status} {mime} {error}")
    assert not errors, errors
    print(f"{len(cases)} W3C Protocol query cases matched")


def exchanges(path):
    m = rdf.Graph().parse(path, format="turtle")
    for case in m.items(next(m.objects(predicate=MF.entries))):
        action = m.value(case, MF.action)
        items = m.items(m.value(action, HTTP.requests))
        for request in items:
            headers = m.value(request, HTTP.headers)
            fields = {
                str(m.value(h, HTTP.fieldName)).lower(): str(m.value(h, HTTP.fieldValue))
                for h in (m.items(headers) if headers else [])
            }
            yield (case, str(m.value(request, HTTP.methodName)),
                   str(m.value(request, HTTP.absolutePath)), fields,
                   m, request, m.value(request, HTTP.resp))


def descriptions(db, root):
    """The W3C manifest leaves RDFS consistency to implementers. Check
    the complete vocabulary actually emitted by this endpoint."""
    sd = rdf.Namespace("http://www.w3.org/ns/sparql-service-description#")
    route = PATH.format("description")
    endpoint = f"http://127.0.0.1:{db.port}" + route
    create(db, "description")
    seen = set()
    for case, verb, path, headers, m, _, response in exchanges(root / "service-description/manifest.ttl"):
        assert verb == "GET" and path == "/sparql" and headers == {"accept": "text/turtle"}
        assert str(m.value(response, MF.expectedFormat)) == "RDF"
        status, mime, body = call(db, verb, route, headers)
        assert status == 200 and mime == "text/turtle"
        result = rdf.Graph().parse(data=body.decode(), format="turtle")
        ask = m.value(response, MF.expectedSPARQLMatch)
        if ask:
            query = str(ask).replace("http://www.example/sparql", endpoint)
            assert result.query(query).askAnswer is True
        schema = m.value(response, MF.expectedSchemaConformance)
        if schema:
            assert str(schema) == str(sd)
            subject, = result.subjects(rdf.RDF.type, sd.Service)
            assert set(result.subjects()) == {subject}
            assert set(result.predicates()) == {rdf.RDF.type, sd.endpoint, sd.supportedLanguage, sd.resultFormat}
            assert set(result.objects(subject, sd.endpoint)) == {rdf.URIRef(endpoint)}
            assert set(result.objects(subject, sd.supportedLanguage)) == {sd.SPARQL11Query}
            formats = set(result.objects(subject, sd.resultFormat))
            assert len(formats) == 7 and all(isinstance(f, rdf.URIRef) for f in formats)
        seen.add(case)
    assert len(seen) == 3
    print("3 W3C service description cases matched (including local vocabulary checks)")


def load_step(db, graph, verb, selector, m, request):
    """Build the test precondition via the existing native write API.
    This does not test the Graph Store write methods or Location handling."""
    if not selector:
        assert verb == "POST"
        selector = "?graph=urn:fixture:assigned"
    if selector == "?default":
        target = "DEFAULT"
    else:
        assert selector.startswith("?graph=")
        iri = unquote_plus(selector[7:])
        assert re.fullmatch(r"http://www[.]example/gsp/person/[a-zA-Z0-9.%]+|urn:fixture:assigned", iri)
        target = f"GRAPH <{iri}>"
    if verb == "DELETE":
        text = "DROP SILENT " + target
    else:
        assert verb in {"POST", "PUT"}
        data = m.value(m.value(request, HTTP.body), CNT.chars)
        fields = {str(m.value(h, HTTP.fieldName)).lower(): str(m.value(h, HTTP.fieldValue))
                  for h in m.items(m.value(request, HTTP.headers))}
        content_type = fields["content-type"]
        if content_type.startswith("multipart/form-data"):
            message = BytesParser(policy=policy.default).parsebytes(
                f"Content-Type: {content_type}\r\n\r\n{data}".encode())
            parts = [p.get_content() for p in message.iter_parts() if p.get_content_type() == "text/turtle"]
            assert len(parts) == 2
        else:
            assert content_type.startswith("text/turtle")
            parts = [str(data)]
        triples = "\n".join(rdf.Graph().parse(data=part, format="turtle").serialize(format="nt")
                            for part in parts)
        if target == "DEFAULT":
            # A lone unqualified DATA operation goes to the user's RDF graph.
            assert verb == "PUT"
            text = "CLEAR DEFAULT; INSERT DATA { " + triples + " }"
        else:
            clear = "DROP SILENT " + target + "; " if verb == "PUT" else ""
            text = clear + "INSERT DATA { " + target + " { " + triples + " } }"
    db.call("/api/sparql/update", {"graphId": graph, "update": text})


def indirect_reads(db, root):
    """Only the GET and HEAD exchanges, with the manifest's expected RDF.
    Use one fresh Garden per connection and compare graphs up to blank IDs."""
    source = root / "graph-store-protocol/manifest-indirect.ttl"
    connections = {}
    reads = 0
    for case, verb, path, headers, m, req, response in exchanges(source):
        if case not in connections:
            graph = f"indirect-{len(connections)}"
            create(db, graph)
            connections[case] = graph
        assert path.startswith("/gsp") and not set(headers).difference({"accept", "content-type"})
        selector = path[4:].replace("$LOCATION$", "urn%3Afixture%3Aassigned")
        if verb not in {"GET", "HEAD"}:
            load_step(db, connections[case], verb, selector, m, req)
            continue
        route = "/api/rdf/{}/data".format(connections[case]) + selector
        status, mime, body = call(db, verb, route, headers)
        expected = str(m.value(response, MF.expectedStatus)).rsplit("#", 1)[-1]
        assert status == {"OK": 200, "NotFound": 404}[expected], (case, path, status)
        if verb == "HEAD":
            assert body == b""
        if status == 200:
            assert mime == "text/turtle"
            if verb == "GET":
                text = m.value(m.value(response, HTTP.body), CNT.chars)
                expected_graph = rdf.Graph().parse(data=str(text), format="turtle")
                actual = rdf.Graph().parse(data=body.decode(), format="turtle")
                assert isomorphic(expected_graph, actual), (case, path, len(expected_graph), len(actual))
        reads += 1
    assert len(connections) == 9 and reads == 12
    print("12 W3C indirect Graph Store GET/HEAD steps matched, prepared by native updates")


def clients(db, route, token):
    url = f"http://127.0.0.1:{db.port}" + route
    auth = "Bearer " + token
    for method in ["GET", "POST", "POST_FORM"]:
        store = SPARQLStore(query_endpoint=url, returnFormat="json", method=method,
                            headers={"Authorization": auth})
        result = store.query("SELECT ?n WHERE { GRAPH <urn:a> { ?s <urn:name> ?n } }")
        assert [tuple(r) for r in result] == [(rdf.Literal("Cádiz", lang="es"),)]
        store.close()
        print("PASS RDFLib", method)
    for method, mode in [(sw.GET, sw.URLENCODED), (sw.POST, sw.POSTDIRECTLY), (sw.POST, sw.URLENCODED)]:
        client = sw.SPARQLWrapper(url)
        client.addCustomHttpHeader("Authorization", auth)
        client.setReturnFormat(sw.JSON)
        client.setMethod(method)
        client.setRequestMethod(mode)
        client.setQuery("ASK { GRAPH <urn:a> { ?s <urn:name> \"Cádiz\"@es } }")
        assert client.queryAndConvert()["boolean"] is True
        print("PASS SPARQLWrapper", method, mode)


def graph_store(db, route, limited, wrong_scope):
    data = route.removesuffix("/sparql") + "/data"
    headers = {"Accept": "text/turtle"}
    sd = rdf.Namespace("http://www.w3.org/ns/sparql-service-description#")
    status, mime, doc = call(db, "GET", route, headers, token=limited)
    assert (status, mime) == (200, "text/turtle"), (status, mime)
    desc = rdf.Graph().parse(data=doc, format="turtle")
    node, = list(desc.subjects(rdf.RDF.type, sd.Service))
    assert list(desc.objects(node, sd.endpoint)) == [rdf.URIRef(f"http://127.0.0.1:{db.port}" + route)]
    assert list(desc.objects(node, sd.supportedLanguage)) == [sd.SPARQL11Query]
    assert len(set(desc.objects(node, sd.resultFormat))) == 7 and len(desc) == 10
    assert call(db, "GET", route, {"Accept": JSON}, token=limited)[0] == 406
    assert call(db, "GET", route, token="")[0] == 401
    print("PASS service description, endpoint address and formats")

    select = "?graph=urn%3Aa"
    for key, expected in [("", 401), (wrong_scope, 403)]:
        assert call(db, "GET", data + select, token=key)[0] == expected
    outside = data.replace("/client/", "/outside/")
    assert call(db, "GET", outside + select, token=limited)[0] == 403
    assert call(db, "GET", "/o/user%3Aowner/g/client" + outside + select)[0] == 403
    status, mime, body = call(db, "GET", data + select, headers, token=limited)
    assert (status, mime) == (200, "text/turtle"), (status, mime)
    triple, = rdf.Graph().parse(data=body, format="turtle")
    assert triple == (rdf.URIRef("urn:s"), rdf.URIRef("urn:name"), rdf.Literal("Cádiz", lang="es"))
    assert call(db, "HEAD", data + select, headers, token=limited) == (200, mime, b"")
    for method in ["POST", "PUT", "DELETE", "PATCH"]:
        assert call(db, method, data + select, token=limited)[0] == 405
    for bad in ["", "?default=1", "?graph=relative", "?default&graph=urn:a", "?graph=urn:a&graph=urn:b"]:
        assert call(db, "GET", data + bad, token=limited)[0] == 400
    for method in ["GET", "HEAD"]:
        assert call(db, method, data + "?graph=urn:absent", token=limited)[0] == 404
    db.call("/api/sparql/update", dict(graphId="client", update="CREATE GRAPH <urn:vacant>"))
    for selector in ["?graph=urn:vacant", "?default"]:
        status, mime, body = call(db, "GET", data + selector, token=limited)
        assert (status, mime, body) == (200, "application/n-triples", b""), (status, mime, len(body))
    assert call(db, "GET", data + select, {"Accept": JSON}, token=limited)[0] == 406
    print("PASS single graph export, default, missing, empty, HEAD, no graph mutations and scoped access")


def application(db):
    create(db, "client", ['GRAPH <urn:a> { <urn:s> <urn:name> "Cádiz"@es }'])
    create(db, "outside", ['GRAPH <urn:a> { <urn:s> <urn:name> "Other" }'])
    route = PATH.format("client")
    def grant(profile):
        obj, _, _ = db.call("/me/api-keys", dict(label="Protocol " + profile, grant=profile,
                                                   graphs=["client"], expires="30m"))
        return obj["secret"]
    limited, wrong_scope = grant("read-only"), grant("authoring")
    endpoint = f"http://127.0.0.1:{db.port}" + route
    for prologue, expected in [
        ("", endpoint.rsplit("/", 1)[0] + "/a"),
        ("BASE <relative/> ", endpoint.rsplit("/", 1)[0] + "/relative/a"),
        ("BASE <https://example.invalid/> ", "https://example.invalid/a"),
    ]:
        args = urlencode(dict(query=prologue + 'SELECT (<a> AS ?t) (IRI("a") AS ?i) WHERE {}'))
        status, mime, raw = call(db, "GET", route + "?" + args, token=limited)
        assert (status, mime) == (200, JSON), (status, raw)
        row, = json.loads(raw)["results"]["bindings"]
        assert {term["value"] for term in row.values()} == {expected} and len(row) == 2, row
    print("PASS endpoint default, relative and absolute BASE including IRI()")
    query = "SELECT ?n WHERE { GRAPH <urn:a> { <urn:s> <urn:name> ?n } }"
    select = "?" + urlencode(dict(query=query))
    assert call(db, "GET", route + select, token="")[0] == 401
    assert call(db, "GET", route + select, token=wrong_scope)[0] == 403
    assert call(db, "GET", PATH.format("outside") + select, token=limited)[0] == 403
    prefix = "/o/user%3Aowner/g/client"
    assert call(db, "GET", prefix + PATH.format("outside") + select)[0] == 403
    for path in [route, prefix + route]:
        status, mime, data = call(db, "GET", path + select, token=limited)
        assert (status, mime) == (200, JSON), (status, mime)
        rows = json.loads(data)["results"]["bindings"]
        assert len(rows) == 1 and rows[0]["n"]["value"] == "Cádiz"
    print("PASS local door, graph-limited credential, missing and insufficient permissions")
    def direct(text, accept, token=limited):
        return call(db, "POST", route, {"Accept": accept, "Content-Type": DIRECT},
                    text.encode(), token)
    values = "SELECT ?v { VALUES ?v { 1 2 3 4 } }"
    for q, status in [
        ("CLEAR ALL", 400),
        ("INSERT DATA { GRAPH <urn:z> { <urn:x> <urn:y> 1 } }", 400),
        ("ASK { SERVICE <urn:no-remote> { ?s ?p ?o } }", 400),
        (values, 422),
        ("ASK {}" + " " * 1048576, 413),
    ]:
        actual, media, body = direct(q, JSON)
        assert actual == status and media == "application/json", (actual, status, media)
        assert "results" not in json.loads(body)
    assert direct(query, "text/turtle")[0] == 406
    assert direct(query, "*/*;q=0")[0] == 406
    for accept, expected in [
        ("application/sparql-results+json;q=0, */*", "application/sparql-results+xml"),
        ("application/sparql-results+xml;q=0, application/*", JSON),
        ("text/csv;q=0.9, */*;q=0.2", "text/csv"),
        ("text/tab-separated-values", "text/tab-separated-values"),
    ]:
        status, media, body = direct(query, accept)
        assert (status, media) == (200, expected) and "Cádiz" in body.decode(), (status, media)
    for mime, fmt in [("text/turtle", "turtle"), ("application/n-triples", "nt"),
                      ("application/rdf+xml", "xml")]:
        construct = "CONSTRUCT { <urn:result> <http://example/name> ?n } WHERE " + query.split("WHERE ")[1]
        status, media, body = direct(construct, mime)
        assert (status, media) == (200, mime)
        graph = rdf.Graph().parse(data=body, format=fmt)
        assert len(graph) == 1 and next(graph.objects()) == rdf.Literal("Cádiz", lang="es")
    print("PASS negotiated representations, query-only, row and request ceilings")
    # The other route still returns its existing JSON shape and a signed cursor.
    native = dict(query=values, graphId="client", maxRows=2)
    first, _, _ = db.call("/api/sparql/query", native)
    assert first.get("next") and len(first["rows"]) == 2
    last, _, _ = db.call("/api/sparql/query", dict(**native, cursor=first["next"]))
    assert "next" not in last and last.get("offset") == 2 and len(last["rows"]) == 2
    assert len({r["v"] for r in first["rows"] + last["rows"]}) == 4
    print("PASS native SELECT cursor after a refused standard response")
    graph_store(db, route, limited, wrong_scope)
    clients(db, route, limited)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gardend", type=Path)
    parser.add_argument("checkout", type=Path)
    args = parser.parse_args()
    if not __debug__:
        parser.error("checks require Python assertions")
    suite = fixture_checkout(args.checkout)
    tests = list(fixtures(suite))
    assert len(tests) == 20 and len({t[0] for t in tests}) == 20
    with tempfile.TemporaryDirectory(prefix="garden-protocol-") as temporary:
        with Cell(Path(temporary), args.gardend, {"GARDEN_SPARQL_MAX_ROWS": "3"}) as db:
            protocol(db, tests)
            application(db)
            descriptions(db, suite.parent)
    with tempfile.TemporaryDirectory(prefix="garden-gsp-") as temporary:
        with Cell(Path(temporary), args.gardend, {}) as db:
            indirect_reads(db, suite.parent)


if __name__ == "__main__":
    main()
