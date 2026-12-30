// Which shots a visual run takes, and which it remembers as failed (<out>/failed-<checkout>.json). For scripts/shots.mjs.

import { createHash } from 'node:crypto'

/** The list's name. Checkouts share the default <out>, so each has its own: one must not clear or retake another's. */
export const failedName = (webRoot) => `failed-${createHash('sha256').update(webRoot).digest('hex').slice(0, 8)}.json`

export const shotKey = (state, width, scheme) => `${state}-${width}-${scheme}`

/** `--only a,b`: the states whose name contains one of the terms. With `failed`, only the states listed there. */
export function selectStates(states, only, failed) {
  const unknown = only.filter((term) => !states.some((s) => s.name.includes(term)))
  if (unknown.length) throw new Error(`--only matches no state: ${unknown.join(', ')}`)
  return states.filter(
    (s) => (!only.length || only.some((term) => s.name.includes(term))) && (!failed || failed.some((f) => f.state === s.name)),
  )
}

/**
 * The next list. A shot this run took is listed only if it failed now; one it did not take (`--only`, `--failed`,
 * other widths) keeps its entry, unless its state no longer exists.
 */
export function mergeFailed(previous, taken, failedNow, names) {
  const kept = previous.filter((f) => !taken.has(shotKey(f.state, f.width, f.scheme)) && names.includes(f.state))
  return [...kept, ...failedNow]
}
