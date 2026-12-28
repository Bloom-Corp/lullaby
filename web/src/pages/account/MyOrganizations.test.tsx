// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest'
import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { MemoryRouter } from 'react-router'

vi.mock('@/lib/auth', () => ({ useAuth: () => [{ isAdmin: false, user: { id: 'u1' } }] }))

import { MyOrganizations } from './MyOrganizations'

const org = (id: string, over: object = {}) => ({
  id, name: `Org ${id}`, slug: id, domains: [], has_sso: false, created_at: '2026-01-01T00:00:00Z', kind: 'organization', ...over,
})
const seat = (roles: string[], scopes: string[]) => ({ my_status: 'active', my_roles: roles, my_scopes: scopes })

/** Serves the two reads the page needs and records every path asked for. */
function serve(orgs: unknown[], profile: object = {}) {
  const paths: string[] = []
  vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL) => {
    const path = new URL(String(input instanceof Request ? input.url : input), 'http://localhost').pathname
    paths.push(path)
    const body = path === '/organizations' ? orgs : path === '/profile' ? { id: 'u1', tenants: [], ...profile } : null
    return new Response(JSON.stringify(body), { status: body ? 200 : 404, headers: { 'Content-Type': 'application/json' } })
  }))
  return paths
}

const show = () => render(<MemoryRouter><MyOrganizations /></MemoryRouter>)

afterEach(() => { cleanup(); vi.unstubAllGlobals() })

describe('MyOrganizations', () => {
  it('draws every row from the list alone: no request per organization', async () => {
    const paths = serve([
      org('a', seat(['admin'], ['org:members:write'])),
      org('b', { kind: 'team', ...seat(['member'], ['org:members:read']) }),
      org('c'),
    ])
    show()
    expect(await screen.findByText('Org a')).toBeTruthy()
    expect(paths.sort()).toEqual(['/organizations', '/profile'])
    expect(screen.getByText('Team')).toBeTruthy()
    expect(screen.getAllByRole('link', { name: 'Manage' }).map((l) => l.getAttribute('href'))).toEqual(['/account/organizations/a'])
    expect(screen.getAllByRole('button', { name: /Switch/ })).toHaveLength(2)
    expect(screen.getAllByRole('button', { name: /Leave/ })).toHaveLength(2)
    // No seat in the answer: the organization is named, and nothing can be done with it.
    expect(screen.getByText('Inactive')).toBeTruthy()
    expect(screen.getByText('No roles')).toBeTruthy()
  })

  it('uses the profile for a row an older server sends without a seat', async () => {
    serve([org('a'), org('b')], { tenants: [{ id: 'a', kind: 'team', slug: 'a', roles: ['admin'], scopes: ['org:members:write'] }] })
    show()
    expect(await screen.findByText('Org a')).toBeTruthy()
    expect(screen.getByText('Team')).toBeTruthy()
    expect(screen.getByText('admin')).toBeTruthy()
    expect(screen.getAllByRole('link', { name: 'Manage' })).toHaveLength(1)
    expect(screen.getAllByRole('button', { name: /Switch/ })).toHaveLength(1)
    // No active seat in the profile either: still named only.
    expect(screen.getByText('Inactive')).toBeTruthy()
  })

  it('puts the current organization first, however far down the list it is', async () => {
    serve(Array.from({ length: 150 }, (_, i) => org(String(i), seat(['member'], []))), { active_org: { id: '140' } })
    show()
    expect(await screen.findByText('Current')).toBeTruthy()
    expect(screen.getAllByText(/^Org /)[0].textContent).toBe('Org 140')
  })

  it('draws a long list a step at a time', async () => {
    serve(Array.from({ length: 205 }, (_, i) => org(String(i), seat(['member'], []))))
    show()
    expect(await screen.findByText('Org 99')).toBeTruthy()
    expect(screen.queryByText('Org 100')).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: 'Show more (105 left)' }))
    expect(screen.getByText('Org 199')).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Show more (5 left)' }))
    expect(screen.getByText('Org 204')).toBeTruthy()
    expect(screen.queryByRole('button', { name: /Show more/ })).toBeNull()
  })
})
