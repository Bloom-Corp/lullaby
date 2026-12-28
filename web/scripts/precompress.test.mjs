import { mkdtemp, mkdir, readdir, readFile, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { brotliDecompressSync, gunzipSync } from 'node:zlib'
import { afterEach, expect, test } from 'vitest'
import { precompress } from './precompress.mjs'

let dir

afterEach(() => rm(dir, { recursive: true, force: true }))

test('writes brotli and gzip siblings for the scripts, styles and SVGs of assets/ only', async () => {
  dir = await mkdtemp(path.join(tmpdir(), 'lullaby-precompress-'))
  await mkdir(path.join(dir, 'assets'))
  const names = ['assets/a-1.js', 'assets/a-1.css', 'assets/a-1.svg', 'assets/a-1.woff2', 'index.html']
  for (const name of names) await writeFile(path.join(dir, name), `${name} `.repeat(200))

  await precompress().writeBundle({ dir }, Object.fromEntries(names.map((name) => [name, {}])))

  for (const name of ['assets/a-1.js', 'assets/a-1.css', 'assets/a-1.svg']) {
    const source = await readFile(path.join(dir, name))
    const brotli = await readFile(path.join(dir, `${name}.br`))
    const gzip = await readFile(path.join(dir, `${name}.gz`))
    expect(brotliDecompressSync(brotli)).toEqual(source)
    expect(gunzipSync(gzip)).toEqual(source)
    expect(brotli.length).toBeLessThan(source.length)
  }
  expect((await readdir(path.join(dir, 'assets'))).filter((f) => /\.(br|gz)$/.test(f))).toHaveLength(6)
  expect(await readdir(dir)).toEqual(['assets', 'index.html'])
})
