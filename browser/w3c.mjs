// w3c.py owns fixture selection, parsing and comparison with published results.
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { pathToFileURL } from 'node:url'
import { isDeepStrictEqual } from 'node:util'

const dir = process.argv[2]
const wasm = await import(pathToFileURL(join(dir, 'gardend_browser.js')))
let calls = 0
globalThis.fetch = async () => {
  calls++
  throw new Error('No network')
}
await wasm.default({ module_or_path: readFileSync(join(dir, 'gardend_browser_bg.wasm')) })

function run({ data, query }) {
  let catalog, pages
  try {
    catalog = new wasm.Index(data)
    pages = catalog.pages(query)
    const answer = JSON.parse(pages.page(0))
    if ('boolean' in answer) {
      assert.equal(pages.length, 1)
      assert.equal(pages.total, undefined)
    } else {
      assert.equal(pages.length, Math.max(1, Math.ceil(pages.total / 100)))
      for (let i = 1; i < pages.length; i++) {
        const next = JSON.parse(pages.page(i))
        assert.deepEqual(next.head, answer.head)
        answer.results.bindings.push(...next.results.bindings)
      }
      assert.equal(answer.results.bindings.length, pages.total)
    }
    // Volatile queries still have to match their published answers. Do
    // not demand that two executions of them produce the same terms.
    if (!/\b(now|rand|bnode|struuid|uuid)\s*\(/i.test(query)) {
      const whole = JSON.parse(catalog.query(query))
      if (!isDeepStrictEqual(whole, answer)) return { answer, whole }
    }
    return { answer }
  } catch (error) {
    return { error: String(error) }
  } finally {
    pages?.free()
    catalog?.free()
  }
}

const replies = JSON.parse(readFileSync(0, 'utf8')).map(run)
assert.equal(calls, 0)
process.stdout.write(JSON.stringify(replies))
