"""Check the actual browser module in Node against the server workload oracles.

Run after scripts/buildbox browser. Uses only generated records, reads the
local ES module and WASM file, and requires no server, Java or network.
"""
import argparse
import json
from pathlib import Path
import runpy
import subprocess
from types import SimpleNamespace

contracts = runpy.run_path(str(Path(__file__).resolve().parents[1] / "scripts/compare-sparql.py"))

# Use explicit bytes for wasm-bindgen. Transfer the serialized table across
# the boundary just as the guest worker does, including its literal spellings.
NODE = r"""
import {pathToFileURL} from 'node:url'
import {readFileSync} from 'node:fs'
import {join} from 'node:path'
import assert from 'node:assert/strict'
const folder = process.argv[1]
const lib = await import(pathToFileURL(join(folder, 'gardend_browser.js')))
await lib.default({module_or_path: readFileSync(join(folder, 'gardend_browser_bg.wasm'))})
const {trig, queries} = JSON.parse(readFileSync(0, 'utf8'))
const parsed = JSON.parse(lib.parse(trig, 'application/trig'))
const term = ([kind, text, lang, dt]) => {
  if (kind === 'i') return '<' + text + '>'
  if (kind === 't') return text
  assert.equal(kind, 'l')
  return JSON.stringify(text) + (lang ? '@' + lang :
    dt === 'http://www.w3.org/2001/XMLSchema#string' ? '' : '^^<' + dt + '>')
}
const dict = parsed.terms.map(term)
const nq = parsed.rows.map(([s, p, o, g]) =>
  [dict[s], dict[p], dict[o], '<' + parsed.graphs[g][0] + '> .'].join(' ')).join('\n')
const index = new lib.Index(nq)
assert.equal(index.size, parsed.rows.length)
assert.equal(parsed.graphs.reduce((s, [,n]) => s+n, 0), index.size)
const answers = {}
for (const [name, query] of Object.entries(queries)) {
  const full = JSON.parse(index.query(query))
  const pages = index.pages(query)
  assert.equal(pages.total, full.results.bindings.length, name)
  assert.equal(pages.length, Math.max(1, Math.ceil(pages.total / 100)), name)
  const seen = []
  for (let i = 0; i < pages.length; i++) {
    const answer = JSON.parse(pages.page(i))
    assert.deepEqual(answer.head, full.head, name)
    assert.ok(answer.results.bindings.length <= 100, name)
    seen.push(...answer.results.bindings)
  }
  // These generated SELECTs have no outer ORDER BY. Two evaluations can
  // produce different orders. Compare the full bags, including repeats.
  const bag = rows => rows.map(row => JSON.stringify(row)).sort()
  assert.deepEqual(bag(seen), bag(full.results.bindings), name)
  assert.throws(() => pages.page(pages.length))
  pages.free()
  answers[name] = full
}
assert.equal(JSON.parse(index.query('ASK {GRAPH ?g {?s ?p ?o}}')).boolean, true)
assert.throws(() => index.query('DROP ALL'))
assert.throws(() => index.query('SELECT * { SERVICE <https://no-network.invalid/> { ?s ?p ?o } }'))
assert.equal(index.size, parsed.rows.length)
assert.equal(JSON.parse(lib.forms('<urn:t:3> <urn:form> "002"^^<http://www.w3.org/2001/XMLSchema#integer> .'))[0][1][1], '002')
index.free()
const titles = ['', ' ', 'a'.repeat(15), 'a'.repeat(16), 'The Birth of Tragedy', '東京にある図書館']
const probe = new lib.Index(titles.map((v,i) =>
  '<urn:s' + i + '> <urn:title> ' + JSON.stringify(v) + ' <urn:g> .').join('\n') + '\n')
for (const expr of ['?title', '?title && true', 'false || ?title', 'STRLEN(?title)>0']) {
  const rows = JSON.parse(probe.query(
    'SELECT ?s { GRAPH ?g { ?s <urn:title> ?title } FILTER(' + expr + ') } ORDER BY ?s'
  )).results.bindings
  assert.deepEqual(rows.map(row => row.s.value), titles.map((_, i) => 'urn:s' + i).slice(1), expr)
}
// A direct condition sees the left row. A nested group has no ?edition.
const condition = 'GRAPH <urn:g> { ?s <urn:title> ?t } FILTER (?edition = 1)'
for (const [body, hits] of [[condition, titles.length], ['{ ' + condition + ' }', 0]]) {
  const rows = JSON.parse(probe.query(
    'SELECT ?edition ?s { VALUES ?edition { 1 2 } OPTIONAL { ' + body + ' } }'
  )).results.bindings
  assert.equal(rows.length, hits ? hits + 1 : 2, body)
  assert.deepEqual(rows.filter(r => r.s).map(r => r.edition.value), Array(hits).fill('1'), body)
}
const ask = probe.pages('ASK {}')
assert.equal(ask.total, undefined)
assert.equal(JSON.parse(ask.page(0)).boolean, true)
ask.free()
const ids = probe.pages('SELECT (UUID() AS ?u) {VALUES ?x { ' + '1 '.repeat(301) + ' }}')
assert.equal(ids.total, 301)
const page = ids.page(0)
assert.notEqual(page, ids.page(2))
assert.equal(ids.page(0), page)
assert.equal(JSON.parse(ids.page(3)).results.bindings.length, 1)
ids.free()
{
  // A repeated long title produces more than 16 MiB in JSON. Check every
  // decoded binding on a reverse walk, including compressed blocks.
  const label = '臺,{"} · ' + 'P'.repeat(3072)
  const n = 6011
  const q = 'SELECT ?n (' + JSON.stringify(label) + ' AS ?title) WHERE { VALUES ?n { ' +
    Array.from({length:n}, (_, i) => i).join(' ') + ' }} ORDER BY ?n'
  assert.throws(() => probe.query(q))
  const pages = probe.pages(q)
  assert.equal(pages.length, Math.ceil(n/100))
  assert.equal(pages.total, n)
  let checked = 0
  for (let i = pages.length - 1; i >= 0; i--) {
    const rows = JSON.parse(pages.page(i)).results.bindings
    for (const [j, row] of rows.entries()) {
      assert.equal(row.n.value, String(i * 100 + j))
      assert.equal(row.title.value, label)
      checked++
    }
  }
  assert.equal(checked, n)
  pages.free()
}
probe.free()
console.log(JSON.stringify(answers))
"""


def check(folder, embedded):
    n, k = 257, 9  # Uneven, including repeated witnesses and partially filled ranges.
    opts = SimpleNamespace(records=n, graphs=k, embedded=embedded, witnesses=True)
    cases = contracts["queries"](n, k, embedded, True)
    graph_data = contracts["work"]["witness_data"](opts)
    trig = contracts["work"]["PREFIX"] + "\n".join(
        update.split("INSERT DATA {", 1)[1].rstrip()[:-1] for update in graph_data)
    request = dict(trig=trig, queries={name: q for name, (q, _) in cases.items()})
    run = subprocess.run(["node", "--input-type=module", "-e", NODE, str(folder.resolve())],
                         input=json.dumps(request), stdout=subprocess.PIPE, timeout=180, text=True, check=True)
    answers = json.loads(run.stdout)
    for name, (_, count) in cases.items():
        raw = json.dumps(answers[name])
        actual = len(answers[name]["results"]["bindings"])
        if count is not None and actual != count:
            raise ValueError(f"{name}: expected {count} solutions, received {actual}")
        reason = contracts["check_graphs"](raw, name, n, k)
        if reason:
            raise ValueError(f"{name}: {reason}")
    print("triple terms" if embedded else "statement fields", len(cases), "query shapes passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path)
    args = parser.parse_args()
    for mode in (False, True):
        check(args.folder, mode)
    subprocess.run(["node", Path(__file__).with_name("check-terms.mjs"), args.folder], check=True)
