// Writes `<file>.br` and `<file>.gz` beside every script, stylesheet and SVG a build puts under `assets/`. The server
// sends one of them to a browser that accepts it (crates/api/src/routes.rs). Only these files get siblings: their
// names carry a content hash, so a sibling can never be older than its file, and none of them is made per request.
// Brotli 11 is too slow to run while serving, so it is done once here.
import { readFile, writeFile } from 'node:fs/promises'
import path from 'node:path'
import { promisify } from 'node:util'
import { brotliCompress, constants, gzip } from 'node:zlib'

const br = promisify(brotliCompress)
const gz = promisify(gzip)

/** The Vite plugin, run once the bundle is on disk. */
export function precompress() {
  return {
    name: 'lullaby-precompress',
    apply: 'build',
    async writeBundle(options, bundle) {
      const names = Object.keys(bundle).filter((name) => /^assets\/.*\.(js|css|svg)$/.test(name))
      await Promise.all(
        names.map(async (name) => {
          const file = path.join(options.dir, name)
          const raw = await readFile(file)
          const params = { [constants.BROTLI_PARAM_QUALITY]: 11, [constants.BROTLI_PARAM_SIZE_HINT]: raw.length }
          await Promise.all([
            br(raw, { params }).then((out) => writeFile(`${file}.br`, out)),
            gz(raw, { level: 9 }).then((out) => writeFile(`${file}.gz`, out)),
          ])
        }),
      )
    },
  }
}
