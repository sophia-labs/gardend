// Run with node --expose-gc browser/bench-pages.mjs ABSOLUTE_BUILD_DIR.
// Both paths use the same Index, query, serializer, rows and page size.
// No files are read except the module. No queries or input leave this process.
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { pathToFileURL } from 'node:url'
import { performance } from 'node:perf_hooks'

const files = process.argv[2]
const lib = await import(pathToFileURL(resolve(files, 'gardend_browser.js')))
const memory = await lib.default({ module_or_path: readFileSync(resolve(files, 'gardend_browser_bg.wasm')) })
const query = 'SELECT ?s ?o { GRAPH ?g { ?s <urn:cites> ?o } } ORDER BY ?s'
const row = i => '<urn:x:' + String(i).padStart(6, '0') + '> <urn:cites> <urn:y:' + i + '> <urn:g:' + (i % 8) + '> .\n'
const heap = () => process.memoryUsage().heapUsed
const now = () => performance.now()
const ms = t => Math.round(100 * t) / 100
const page = 100

function trial(index, count, packed) {
  global.gc()
  const before = heap(), start = now()
  const answer = packed ? index.pages(query) : index.query(query)
  const encoded = now()
  const first = JSON.parse(packed ? answer.page(0) : answer)
  const rows = first.results.bindings
  const total = packed ? answer.total : rows.length
  const visible = rows.slice(0, page)
  const delivered = now(), initialHeap = heap() - before
  assert.equal(total, count)
  assert.equal(rows.length, packed ? Math.min(count, page) : count)
  assert.equal(visible[0].o.value, 'urn:y:0')
  const retained = packed ? answer.length > 1 : answer.length <= 4 * 1024 * 1024 && count > page
  const blocks = []
  if (!packed && retained) {
    for (let i = 0; i < count; i += page) blocks.push(JSON.stringify(rows.slice(i, i + page)))
  }
  const ready = now()
  if (packed) assert.equal(answer.length, Math.ceil(count / page))
  const turns = []
  const last = Math.floor((count - 1) / page)
  if (retained) {
    for (const position of [last, 1, last >> 1, 0, last]) {
      const t = now()
      const block = packed ? JSON.parse(answer.page(position)).results.bindings : JSON.parse(blocks[position])
      turns.push(ms(now() - t))
      assert.equal(block.length, Math.min(page, count - position * page))
      for (const [i, binding] of block.entries()) {
        assert.equal(binding.o.value, 'urn:y:' + (i + position * page))
      }
    }
  }
  const measurement = { count, mode: packed ? 'pages' : 'whole', retained,
    encodeMs: ms(encoded - start), firstMs: ms(delivered - start), readyMs: ms(ready - start),
    firstHeapDelta: initialHeap, wasmEndBytes: memory.memory.buffer.byteLength,
    transferChars: packed ? answer.page(0).length : answer.length, turns }
  if (packed) answer.free()
  return measurement
}

if (!global.gc) throw Error('Use node --expose-gc')
for (const count of [32011, 100003]) {
  const index = new lib.Index(Array.from({ length: count }, (_, i) => row(i)).join(''))
  assert.equal(index.size, count)
  for (const packed of [true, false, false, true, true, false]) {
    const measurement = trial(index, count, packed)
    console.log(JSON.stringify(measurement))
  }
  index.free()
}
