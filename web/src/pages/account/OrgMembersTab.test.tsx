// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest'
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import type { AccountOrgMember, AccountOrgScopes } from '@/lib/api-helpers'

const member = (name: string): AccountOrgMember => ({
  id: `m-${name}`, user_id: `u-${name}`, role: 'member', roles: ['member'], name, email_masked: `${name[0]}***@example.com`,
  joined_at: '2026-11-01T00:00:00Z', status: 'active', has_sso_identity: false,
}) as AccountOrgMember

const api = vi.hoisted(() => ({
  accountOrgs: { membersPage: vi.fn(), members: vi.fn(), removeMember: vi.fn() },
  orgsApi: { addMember: vi.fn() },
}))
vi.mock('@/lib/api-helpers', async (original) => ({ ...(await original<object>()), accountOrgs: api.accountOrgs }))
vi.mock('@/lib/api/orgs', async (original) => ({ ...(await original<object>()), orgsApi: api.orgsApi }))
vi.mock('@/lib/auth', () => ({ useAuth: () => [{ isAdmin: false, user: { id: 'u1' } }] }))

import { OrgMembersTab } from './OrgMembersTab'

const scopes = { roles: [], custom_roles: [], my_scopes: [] } as unknown as AccountOrgScopes
const show = () => render(<OrgMembersTab orgId="o1" scopes={scopes} myUserId="u1" />)

afterEach(() => { cleanup(); vi.resetAllMocks() })

type Query = { limit: number; q?: string; cursor?: string | null }
const sendInvitation = () => {
  fireEvent.change(document.getElementById('add-member-identifier')!, { target: { value: 'new@example.com' } })
  fireEvent.click(screen.getByRole('button', { name: /^member$/i }))
  fireEvent.click(screen.getByRole('button', { name: /Send invitation/ }))
}
const roles = { roles: [{ name: 'member', display_name: 'Member' }], custom_roles: [], my_scopes: [] } as unknown as AccountOrgScopes

describe('OrgMembersTab', () => {
  it('reads one page, then the next on request, and keeps the rows when that request is lost', async () => {
    api.accountOrgs.membersPage.mockResolvedValueOnce({ members: [member('Asha')], nextCursor: 'c1' })
    show()
    expect(await screen.findByText('Asha')).toBeTruthy()
    expect(api.accountOrgs.membersPage).toHaveBeenCalledWith('o1', { limit: 50, q: '' })
    expect(api.accountOrgs.members).not.toHaveBeenCalled()

    api.accountOrgs.membersPage.mockRejectedValueOnce(new Error('Load failed'))
    fireEvent.click(screen.getByRole('button', { name: 'Load more' }))
    expect(await screen.findByRole('alert')).toBeTruthy()
    expect(screen.getByText('Asha')).toBeTruthy()

    api.accountOrgs.membersPage.mockResolvedValueOnce({ members: [member('Bruno')], nextCursor: null })
    fireEvent.click(screen.getByRole('button', { name: 'Load more' }))
    expect(await screen.findByText('Bruno')).toBeTruthy()
    expect(api.accountOrgs.membersPage).toHaveBeenLastCalledWith('o1', { limit: 50, q: '', cursor: 'c1' })
    expect(screen.getByText('Asha')).toBeTruthy()
    expect(screen.queryByRole('button', { name: 'Load more' })).toBeNull()
    expect(screen.queryByRole('alert')).toBeNull()
  })

  it('searches on the server, and says when nobody matches', async () => {
    api.accountOrgs.membersPage.mockResolvedValueOnce({ members: [member('Asha')], nextCursor: 'c1' })
    show()
    await screen.findByText('Asha')
    api.accountOrgs.membersPage.mockResolvedValue({ members: [], nextCursor: null })
    fireEvent.change(screen.getByRole('searchbox', { name: 'Search members' }), { target: { value: 'zed ' } })
    expect(await screen.findByText('No members match')).toBeTruthy()
    expect(api.accountOrgs.membersPage).toHaveBeenLastCalledWith('o1', { limit: 50, q: 'zed' })
    expect(screen.getByRole('searchbox', { name: 'Search members' })).toBeTruthy()
  })

  it('shows no search box for an organization of one page, and a retry when the first read fails', async () => {
    api.accountOrgs.membersPage.mockRejectedValueOnce(new Error('Load failed'))
    show()
    const retry = await screen.findByRole('button', { name: 'Try again' })
    expect(screen.queryByText('No members yet')).toBeNull()
    api.accountOrgs.membersPage.mockResolvedValueOnce({ members: [member('Asha')], nextCursor: null })
    fireEvent.click(retry)
    expect(await screen.findByText('Asha')).toBeTruthy()
    expect(screen.queryByRole('searchbox')).toBeNull()
  })

  it('reads again with the search of the moment a change answers, not of the click', async () => {
    api.accountOrgs.membersPage.mockImplementation(async (_: string, { q }: Query) =>
      q ? { members: [member('Zed')], nextCursor: null } : { members: [member('Asha')], nextCursor: 'c1' })
    let answer!: (value: unknown) => void
    api.orgsApi.addMember.mockReturnValue(new Promise((resolve) => { answer = resolve }))
    render(<OrgMembersTab orgId="o1" scopes={roles} myUserId="u1" />)
    await screen.findByText('Asha')
    sendInvitation()
    await waitFor(() => expect(api.orgsApi.addMember).toHaveBeenCalled())
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'zed' } })
    expect(await screen.findByText('Zed')).toBeTruthy()

    answer({ result: 'added' })
    await waitFor(() => expect(api.accountOrgs.membersPage).toHaveBeenCalledTimes(3))
    expect(api.accountOrgs.membersPage).toHaveBeenLastCalledWith('o1', { limit: 50, q: 'zed' })
    expect(screen.getByText('Zed')).toBeTruthy()
    expect(screen.queryByText('Asha')).toBeNull()
  })

  it('keeps more rows than one page of the server holds when it reads them again', async () => {
    const rows = Array.from({ length: 260 }, (_, i) => member(`M${i}`))
    api.accountOrgs.membersPage.mockImplementation(async (_: string, { limit, cursor }: Query) => {
      const from = Number(cursor ?? 0)
      return { members: rows.slice(from, from + limit), nextCursor: from + limit < rows.length ? String(from + limit) : null }
    })
    api.orgsApi.addMember.mockResolvedValue({ result: 'added' })
    render(<OrgMembersTab orgId="o1" scopes={roles} myUserId="u1" />)
    await screen.findByText('M0')
    for (const last of ['M99', 'M149', 'M199', 'M249']) {
      fireEvent.click(screen.getByRole('button', { name: 'Load more' }))
      await screen.findByText(last)
    }
    api.accountOrgs.membersPage.mockClear()
    sendInvitation()
    await waitFor(() => expect(api.accountOrgs.membersPage).toHaveBeenCalledTimes(2))
    expect(api.accountOrgs.membersPage.mock.calls.map((c) => c[1].limit)).toEqual([200, 50])
    expect(await screen.findByText('M249')).toBeTruthy()
    expect(screen.queryByText('M250')).toBeNull()
    expect(screen.getByRole('button', { name: 'Load more' })).toBeTruthy()
  }, 30_000)

  it('offers Make owner to an owner from their own row when the page could not ask', async () => {
    api.accountOrgs.membersPage.mockResolvedValue({ members: [{ ...member('Me'), user_id: 'u1', role: 'owner' }, member('Asha')], nextCursor: null })
    show()
    await screen.findByText('Asha')
    fireEvent.click(screen.getByRole('button', { name: 'Actions for Asha' }))
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Edit roles' }))
    expect(screen.getByRole('button', { name: 'Make owner' })).toBeTruthy()
  })

  it('shows no member twice when a server without paging answers Load more with the whole list', async () => {
    api.accountOrgs.membersPage.mockResolvedValueOnce({ members: [member('Asha')], nextCursor: 'c1' })
    show()
    await screen.findByText('Asha')
    api.accountOrgs.membersPage.mockResolvedValueOnce({ members: [member('Asha'), member('Bruno')], nextCursor: null })
    fireEvent.click(screen.getByRole('button', { name: 'Load more' }))
    await screen.findByText('Bruno')
    expect(screen.getAllByText('Asha')).toHaveLength(1)
  })
})
