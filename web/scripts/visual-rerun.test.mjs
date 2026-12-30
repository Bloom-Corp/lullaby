import { describe, expect, it } from 'vitest'
import { failedName, mergeFailed, selectStates, shotKey } from './visual-rerun.mjs'

const states = [{ name: 'brand-tint' }, { name: 'console-sheet' }, { name: 'console-list' }]
const names = (list) => list.map((s) => s.name)
const entry = (state, width = 390, scheme = 'dark') => ({ state, width, scheme })

describe('failedName', () => {
  it('is steady for a checkout and differs between two', () => {
    expect(failedName('/a/web')).toBe(failedName('/a/web'))
    expect(failedName('/a/web')).not.toBe(failedName('/b/web'))
  })
})

describe('selectStates', () => {
  it('takes every state by default', () => {
    expect(names(selectStates(states, []))).toEqual(names(states))
  })
  it('takes the states that match any term of a list', () => {
    expect(names(selectStates(states, ['brand-', 'console-sheet']))).toEqual(['brand-tint', 'console-sheet'])
  })
  it('refuses a term that matches nothing', () => {
    expect(() => selectStates(states, ['brand-tint', 'consle'])).toThrow('consle')
  })
  it('takes only the failed states', () => {
    expect(names(selectStates(states, [], [entry('console-list')]))).toEqual(['console-list'])
    expect(selectStates(states, ['brand'], [entry('console-list')])).toEqual([])
  })
})

describe('mergeFailed', () => {
  const all = names(states)
  const taken = (...list) => new Set(list.map((f) => shotKey(f.state, f.width, f.scheme)))

  it('drops a shot that passes now and keeps one that still fails', () => {
    const [a, b] = [entry('brand-tint'), entry('console-sheet')]
    expect(mergeFailed([a, b], taken(a, b), [b], all)).toEqual([b])
  })
  it('keeps the failures this run did not take, at another width or in another state', () => {
    const [a, b] = [entry('brand-tint', 1280), entry('console-sheet')]
    expect(mergeFailed([a, b], taken(entry('brand-tint', 390)), [], all)).toEqual([a, b])
  })
  it('drops a state that no longer exists', () => {
    expect(mergeFailed([entry('gone')], new Set(), [], all)).toEqual([])
  })
})
