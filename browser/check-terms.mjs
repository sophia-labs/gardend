// Exercise the actual module, including the optimizer and Results JSON.
// A list of spellings can have more entries than the corresponding list
// of distinct numbers. Never use the engine as its own expected result.
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { pathToFileURL } from 'node:url'

const root = resolve(process.argv[2])
const lib = await import(pathToFileURL(join(root, 'gardend_browser.js')))
await lib.default({ module_or_path: readFileSync(join(root, 'gardend_browser_bg.wasm')) })
const xsd = 'http://www.w3.org/2001/XMLSchema#'
const literal = (value, type) => JSON.stringify(value) + '^^<' + xsd + type + '>'
function run(store, query) {
  const page = store.pages('PREFIX xsd: <' + xsd + '> ' + query)
  try {
    assert.equal(page.length, 1)
    const rows = JSON.parse(page.page(0)).results.bindings
    assert.equal(rows.length, page.total)
    return rows
  } finally {
    page.free()
  }
}

const forms = {
  integer: ['1', '01', '+1', '0000000000000000000001', '-0', '0', '+0', '-02', '-2'],
  positiveInteger: ['1', '01'],
  nonNegativeInteger: ['+0', '0'],
  byte: ['001', '1'],
  int: ['1', '001', '10', '+10'],
  long: ['1', '0001'],
  unsignedLong: ['001', '1'],
  decimal: ['1.0', '01.000', '-1.20', '1', '0.00000000000000001'],
  double: ['-1.1e1', '-11', '-11.00', '1e0', '01.0', 'NaN', 'INF', '-INF', '-0.0', '0.0'],
  float: ['-1.1e1', '-11', '-11.00', '1e0', '01.0', 'NaN', 'INF', '-INF', '-0.0', '0.0'],
  boolean: ['1', '0', 'true', 'false', 'False'], // retain an ill-typed literal too
  date: ['1886-01-01+00:00', '1886-01-01Z'],
  dateTime: ['1886-01-01T00:00:00Z', '1886-01-01T00:00:00.0+00:00'],
  dateTimeStamp: ['1886-01-01T00:00:00Z'],
  time: ['00:00:00.000Z', '00:00:00Z'],
  duration: ['P12M', 'P1Y', 'PT3600S', 'PT1H'],
  dayTimeDuration: ['PT3600S', 'PT1H'],
  yearMonthDuration: ['P12M', 'P1Y'],
  gMonth: ['--01Z', '--01+00:00'],
  gYear: ['1886', '1886Z'],
  string: ['1886', '00000000000000000001', '門', 'ᾄ'],
}
const terms = Object.entries(forms).flatMap(([type, values]) =>
  values.map(value => ({ type, value, raw: literal(value, type) })))
const separate = new lib.Index(terms.map(({ raw }, i) => '<urn:q:' + i + '> <urn:v> ' + raw + ' .').join('\n'))
const answers = run(separate, 'SELECT ?s ?n (STR(?n) AS ?value) (DATATYPE(?n) AS ?type) { ?s <urn:v> ?n }')
assert.equal(new Set(answers.map(r => r.s.value)).size, terms.length)
for (const r of answers) {
  const { type, value } = terms[Number(r.s.value.slice(6))]
  assert.deepEqual([r.n.value, r.n.datatype ?? xsd + 'string'], [value, xsd + type])
  assert.deepEqual([r.value.value, r.type.value], [value, xsd + type])
}
const joined = run(separate, 'SELECT ?s ?t { ?s <urn:v> ?a . ?t <urn:v> ?b FILTER(sameTerm(?a,?b)) }')
assert.equal(joined.length, terms.length)
assert.ok(joined.every(r => r.s.value === r.t.value))
separate.free()
const together = new lib.Index(terms.map(({ raw }) => '<urn:q> <urn:v> ' + raw + ' .').join('\n'))
assert.equal(together.size, terms.length)
assert.equal(run(together, 'SELECT DISTINCT ?n { ?s <urn:v> ?n }').length, terms.length)
together.free()

// Five sources cite four distinct RDF terms, all denoting the same
// number. A join on ?n has seven matches. A value join has 25.
const values = ['01', '1', '+1', '1', '01']
const unique = values.slice(0, 4)
const triple = '<urn:play> <urn:scene> '
const names = values.map((_, i) => '<urn:source:' + i + '>')
const dataset = new lib.Index(values.flatMap((value, i) => {
  const claim = triple + literal(value, i === 3 ? 'int' : 'integer')
  return [claim + ' ' + names[i] + ' .', '<urn:proof> <urn:quotes> <<( ' + claim + ' )>> ' + names[i] + ' .']
}).join('\n'))
const pattern = 'GRAPH ?g { ' + triple + '?n }'
const select = (expr, body = pattern) => 'SELECT (' + expr + ' AS ?v) WHERE { ' + body + ' }'
let checks = 0
function check(query, expected) {
  const result = run(dataset, query).map(r => r.v?.value).sort()
  assert.deepEqual(result, expected.slice().sort(), query)
  checks++
}
for (const expr of ['?n', 'STR(?n)', 'STR(COALESCE(?x,?n))', 'STR(IF(BOUND(?n),?n,0))',
  'IF(true,?n,0)', 'COALESCE(?n,0)']) check(select(expr), values)
check('SELECT ?n (COUNT(*) AS ?v) WHERE { ' + pattern + ' } GROUP BY ?n', ['1', '1', '1', '2'])
check('SELECT DISTINCT (?n AS ?v) WHERE { ' + pattern + ' }', unique)
for (const agg of ['COUNT', 'SUM']) check(select(agg + '(DISTINCT ?n)'), ['4'])
for (const agg of ['MAX', 'MIN', 'SAMPLE']) {
  check(select(agg + '(?n)', 'GRAPH <urn:source:0> { ' + triple + '?n }'), ['01'])
}
check(select('STR(?n)', 'GRAPH ?g { ?r <urn:quotes> <<( ' + triple + '?n )>> }'), values)
check(select('STR(OBJECT(?t))', 'GRAPH ?g { ?r <urn:quotes> ?t }'), values)
check(select('STR(OBJECT(TRIPLE(<urn:p>, <urn:x>, ?n)))'), values)
check('SELECT (?n AS ?v) ' + names.map(n => 'FROM ' + n).join(' ') + ' WHERE { ' + triple + '?n }', unique)
check(select('?n', triple + '?n'), [])
check(select('?n', pattern + ' FILTER (?n = 1)'), values)
check(select('?n', pattern + ' FILTER (sameTerm(?n, 1))'), ['1'])
check(select('?n', pattern + ' GRAPH ?other {' + triple + '?n }'), values.concat(['01', '01']))
check(select('COUNT(*)', pattern + ' GRAPH ?other { ' + triple + '?m } FILTER (?m = ?n)'), ['25'])
check(select('STR(?n + 1)'), Array(5).fill('2'))
check(select('STR("01"^^xsd:integer + 1)', ''), ['2'])
check(select('STR("0000000000000000000001"^^xsd:integer)', ''), ['0000000000000000000001'])
check(select('STR(DATATYPE(?n))'), values.map((_, i) => xsd + (i === 3 ? 'int' : 'integer')))
check(select('?n', pattern + ' FILTER (?n)'), values)
check(select('?v1', 'VALUES ?v1 { "00"^^xsd:int "-0"^^xsd:integer "0"^^xsd:boolean ' +
  '"1"^^xsd:boolean "01.0"^^xsd:double "0.00"^^xsd:float } FILTER(?v1)'), ['1', '01.0'])
check(select('STR(?n)', 'VALUES ?n { "01"^^xsd:int "1"^^xsd:integer }'), ['01', '1'])
check(select('STR(?n)', pattern + ' FILTER (?n IN (0,1,2))'), values)
check(select('STR(?n)', pattern + ' FILTER (STR(?n)="01")'), ['01', '01'])
dataset.free()
console.log(terms.length, 'source terms and', checks, 'queries over five named graphs passed')

// A label is local to a single solution. Use an actual data label and
// a string that is not syntactically a blank-node label. Repeat inputs.
const blanks = new lib.Index('_:foo <urn:p> <urn:o> .')
const blankQuery = 'SELECT ?data (BNODE("foo") AS ?a) (BNODE("foo") AS ?b) ' +
  '(BNODE("outside the gate") AS ?c) (BNODE() AS ?d) (BNODE() AS ?e) WHERE { ' +
  '?data <urn:p> ?o VALUES ?repeat { 1 1 1 } }'
const used = new Set()
for (let i = 0; i < 2; i++) {
  const rows = run(blanks, blankQuery)
  assert.equal(rows.length, 3)
  for (const r of rows) {
    assert.deepEqual(r.a, r.b)
    for (const t of [r.a, r.c, r.d, r.e]) {
      assert.equal(t.type, 'bnode')
      assert.notEqual(t.value, r.data.value)
      assert.ok(!used.has(t.value))
      used.add(t.value)
    }
  }
}
blanks.free()
console.log('Blank-node labels scoped to six separate solutions')
