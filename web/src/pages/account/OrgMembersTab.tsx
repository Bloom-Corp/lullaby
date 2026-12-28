import { useState, useEffect, useLayoutEffect, useCallback, useRef, type FormEvent } from 'react'
import { ErrorMessage, SuccessMessage } from '@/components/feedback/ErrorMessage'
import { Button } from '@/components/shadcn/button'
import { Input } from '@/components/shadcn/input'
import { UserPlus, Crown } from 'lucide-react'
import { accountOrgs, type AccountOrgInvitation, type AccountOrgMember, type AccountOrgScopes } from '@/lib/api-helpers'
import { addableRoles, orgsApi } from '@/lib/api/orgs'
import { useAuth } from '@/lib/auth'
import { fmt } from '@/lib/utils'
import { adminScopesIn } from '@/lib/customRoles'
import { Card, EmptyState, ListSkeleton, SegmentedControl, SoftField, SoftList, SoftListRow, SoftSection, TintTag, Tray, RowActions } from '@/components/soft/soft-kit'
import { InviteResult, RoleList, RolePicker, StatusChip, errText, shortId } from './orgShared'
import { ConfirmDialog, RoleText, SearchField, useConfirm } from '@/components/dashboard/shared'

const PAGE = 50
/** The server's largest page. */
const MAX_PAGE = 200

export function OrgMembersTab({ orgId, orgName, scopes, myUserId, onLeft, onOwnershipMoved, isOwner = false }: {
  orgId: string
  /** For the confirmations ("Leave Northwind Traders?"). */
  orgName?: string
  scopes: AccountOrgScopes
  myUserId?: string
  /** Called after the signed-in person has left this organization. */
  onLeft?: () => void
  /** Called after ownership has moved, so the page can ask again whether the viewer is still an owner. */
  onOwnershipMoved?: () => void
  /** An owner, a co-owner or a platform admin: who may give an administrative custom role (the server decides). */
  isOwner?: boolean
}) {
  const [auth] = useAuth()
  // The rows shown, and the search they answer. Null until the first page arrives.
  const [list, setList] = useState<{ q: string; members: AccountOrgMember[]; next: string | null } | null>(null)
  const [loading, setLoading] = useState(true)
  const [loadingMore, setLoadingMore] = useState(false)
  // A failed read of the first page, and of a further one: each is retried by its own button.
  const [loadError, setLoadError] = useState('')
  const [moreError, setMoreError] = useState('')
  const [query, setQuery] = useState('')
  const [search, setSearch] = useState('')
  // Offered once the organization is larger than one page; a small one looks as it did.
  const [searchable, setSearchable] = useState(false)
  // Counts the first-page reads: an answer to an older one is dropped.
  const reads = useRef(0)
  const [error, setError] = useState('')
  const [success, setSuccess] = useState('')
  const [editing, setEditing] = useState<string | null>(null)
  const [draft, setDraft] = useState<string[]>([])
  const [draftCustom, setDraftCustom] = useState<string[]>([])
  // Giving or taking away a custom role that manages the organization needs a proof: the member waiting for it.
  const [proofFor, setProofFor] = useState<AccountOrgMember | null>(null)
  const [proofError, setProofError] = useState('')
  const [saving, setSaving] = useState(false)
  const [kind, setKind] = useState<'email' | 'phone'>('email')
  const [identifier, setIdentifier] = useState('')
  const [addRoles, setAddRoles] = useState<string[]>([])
  const [adding, setAdding] = useState(false)
  const [invited, setInvited] = useState<AccountOrgInvitation | null>(null)
  // The member ownership is about to move to. Every transfer, the owner's included, needs a `console_org_transfer` proof.
  const [newOwner, setNewOwner] = useState<AccountOrgMember | null>(null)
  const [transferring, setTransferring] = useState(false)
  const [transferError, setTransferError] = useState('')
  const { confirm, dialog } = useConfirm()

  const members = list?.members ?? []
  // The viewer's own row counts too: the page's separate owner read can be lost on a bad link.
  const owner = isOwner || members.some((m) => m.user_id === myUserId && m.role === 'owner')
  // The server decides; this only hides a control that would be refused.
  const canTransfer = auth.isAdmin || owner
  const stale = !!loadError && !!list && list.q !== search

  const load = useCallback(async (limit: number = PAGE) => {
    const read = ++reads.current
    setLoading(true); setLoadError(''); setMoreError('')
    try {
      // More rows than one answer holds are read page after page, and shown together.
      const rows: AccountOrgMember[] = []
      let cursor: string | null = null
      let wanted = limit
      do {
        const page: { members: AccountOrgMember[]; nextCursor: string | null } =
          await accountOrgs.membersPage(orgId, { limit: Math.min(MAX_PAGE, wanted), q: search, cursor: cursor ?? undefined })
        if (read !== reads.current) return
        rows.push(...page.members)
        cursor = page.nextCursor
        wanted -= MAX_PAGE
      } while (cursor && wanted > 0)
      setList({ q: search, members: rows, next: cursor })
      if (!search && cursor) setSearchable(true)
    } catch (err) {
      if (read === reads.current) setLoadError(errText(err))
    } finally {
      if (read === reads.current) { setLoading(false); setLoadingMore(false) }
    }
  }, [orgId, search])

  useEffect(() => { load() }, [load])

  useEffect(() => {
    const timer = setTimeout(() => setSearch(query.trim()), 300)
    return () => clearTimeout(timer)
  }, [query])

  const loadMore = async () => {
    if (!list?.next) return
    const read = reads.current
    setLoadingMore(true); setMoreError('')
    try {
      const page = await accountOrgs.membersPage(orgId, { limit: PAGE, q: list.q, cursor: list.next })
      if (read !== reads.current) return
      // A server without paging (an old replica in a rolling upgrade) answers the whole list: no row twice.
      setList((l) => {
        if (!l) return l
        const shown = new Set(l.members.map((m) => m.user_id))
        return { q: l.q, members: [...l.members, ...page.members.filter((m) => !shown.has(m.user_id))], next: page.nextCursor }
      })
    } catch (err) {
      // The rows and the cursor stay, so the button asks for the same page again.
      if (read === reads.current) setMoreError(errText(err))
    } finally {
      if (read === reads.current) setLoadingMore(false)
    }
  }

  // A change answers later than the click that made it, and the search or the rows can differ by then: what it
  // reads again comes from here, not from the render of the click.
  const latest = useRef({ load, list })
  useLayoutEffect(() => { latest.current = { load, list } })

  /** Read the shown rows again after a change on the server. */
  const reload = () => {
    const { load, list } = latest.current
    return load(Math.max(PAGE, list?.members.length ?? 0))
  }

  const drop = (userId: string | undefined) => {
    const { load, list } = latest.current
    setList((l) => l && { ...l, members: l.members.filter((x) => x.user_id !== userId) })
    // The last shown row went and more follow: show them.
    if (list?.next && list.members.every((x) => x.user_id === userId)) void load()
  }

  const customRoles = scopes.custom_roles ?? []
  const startEdit = (m: AccountOrgMember) => {
    setEditing(m.user_id); setDraft(m.roles); setDraftCustom((m.custom_roles ?? []).map((r) => r.id)); setError(''); setSuccess('')
  }

  /** Whether the change gives or takes away a custom role that holds an administrative scope. */
  const changesAdministrativeRole = (m: AccountOrgMember) => {
    const had = (m.custom_roles ?? []).map((r) => r.id)
    const changed = [...draftCustom.filter((id) => !had.includes(id)), ...had.filter((id) => !draftCustom.includes(id))]
    return changed.some((id) => adminScopesIn(customRoles.find((r) => r.id === id)?.scopes ?? []).length > 0)
  }

  const save = async (m: AccountOrgMember, proof?: string) => {
    if (draft.length === 0 && draftCustom.length === 0) { setError('Choose at least one role'); return }
    if (proof === undefined && changesAdministrativeRole(m)) { setProofError(''); setProofFor(m); return }
    setSaving(true); setError('')
    try {
      await accountOrgs.setMemberRoles(orgId, m.user_id, draft, draftCustom, proof)
      setEditing(null)
      setProofFor(null)
      setSuccess('Roles updated')
      await reload()
    } catch (err) {
      if (proof !== undefined) setProofError(errText(err)); else setError(errText(err))
    } finally {
      setSaving(false)
    }
  }

  const remove = async (m: AccountOrgMember) => {
    if (!await confirm({ title: 'Remove this member from the organization?', description: 'They lose the roles they hold here.', confirmLabel: 'Remove', destructive: true })) return
    setError(''); setSuccess('')
    try {
      await accountOrgs.removeMember(orgId, m.user_id)
      drop(m.user_id)
      setSuccess('Member removed')
    } catch (err) {
      setError(errText(err))
    }
  }

  const leave = async () => {
    if (!await confirm({
      title: orgName ? `Leave ${orgName}?` : 'Leave this organization?',
      description: 'You lose the roles you hold here. Your account stays. An owner or admin can invite you again.',
      confirmLabel: 'Leave',
      destructive: true,
    })) return
    setError(''); setSuccess('')
    try {
      await orgsApi.leave(orgId)
      setSuccess('You left the organization')
      drop(myUserId)
      onLeft?.()
    } catch (err) {
      setError(errText(err))
    }
  }

  const memberName = (m: AccountOrgMember) => m.name || m.email || m.email_masked || shortId(m.user_id)

  const makeOwner = (m: AccountOrgMember) => { setError(''); setSuccess(''); setTransferError(''); setNewOwner(m) }

  const transfer = async (proof?: string) => {
    if (!newOwner) return
    setTransferring(true); setTransferError('')
    try {
      await orgsApi.transferOwnership(orgId, newOwner.user_id, proof)
      setNewOwner(null)
      setEditing(null)
      setSuccess('Ownership transferred')
      onOwnershipMoved?.()
      await reload()
    } catch (err) {
      setTransferError(errText(err))
    } finally {
      setTransferring(false)
    }
  }

  const add = async (e: FormEvent) => {
    e.preventDefault()
    const value = identifier.trim()
    if (!value) { setError(kind === 'email' ? 'Enter an email address' : 'Enter a phone number'); return }
    if (kind === 'phone' && !/^\+[\d\s()-]{8,20}$/.test(value)) { setError('Enter the phone number with country code, e.g. +14155550123'); return }
    if (!auth.isAdmin && addRoles.length === 0) { setError('Choose at least one role'); return }
    setAdding(true); setError(''); setSuccess(''); setInvited(null)
    try {
      const body = kind === 'email' ? { email: value, roles: addRoles } : { phone: value, roles: addRoles }
      const res = await orgsApi.addMember(orgId, body)
      if (res.result === 'added') setSuccess('Member added')
      else if (res.invitation) setInvited(res.invitation)
      // An invitation the server does not show (an add by account id): it never says whether the account exists.
      else setSuccess('Invitation sent if the account can receive one. They join when they accept it.')
      setIdentifier(''); setAddRoles([])
      await reload()
    } catch (err) {
      setError(errText(err))
    } finally {
      setAdding(false)
    }
  }

  const idLabel = kind === 'email' ? 'Email address' : 'Phone number'

  return (
    <div className="flex flex-col gap-7">
      <SuccessMessage>{success}</SuccessMessage>
      <ErrorMessage error={error} />
      {invited && <InviteResult invitation={invited} />}

      <SoftSection
        title="Add a member"
        footnote={auth.isAdmin
          ? 'As a platform administrator signed in with your second factor, the account is added straight away and roles are optional. Otherwise they get an invitation and join when they accept it. Ownership moves only with Make owner.'
          : 'They get an invitation and join when they accept it, whether or not they already have an account. Ownership moves only with Make owner.'}
      >
        <Card className="p-5">
          <form onSubmit={add} className="flex flex-col gap-4">
            <SegmentedControl
              label="Add by"
              value={kind}
              onChange={(k) => { setKind(k); setIdentifier('') }}
              items={[{ value: 'email', label: 'Email' }, { value: 'phone', label: 'Phone' }]}
              className="self-start"
            />
            <SoftField label={idLabel} htmlFor="add-member-identifier">
              <Input
                id="add-member-identifier"
                type={kind === 'email' ? 'email' : 'tel'}
                placeholder={kind === 'email' ? 'name@example.com' : '+14155550123'}
                value={identifier}
                onChange={(e) => setIdentifier(e.target.value)}
              />
            </SoftField>
            <SoftField label="Roles">
              <RolePicker roles={addableRoles(scopes.roles)} value={addRoles} onChange={setAddRoles} disabled={adding} />
            </SoftField>
            <div className="flex justify-end">
              <Button type="submit" disabled={adding} loading={adding}>
                <UserPlus /> {auth.isAdmin ? 'Add member' : 'Send invitation'}
              </Button>
            </div>
          </form>
        </Card>
      </SoftSection>

      {!list && loading ? <ListSkeleton rows={3} /> : list && !stale && !searchable && !list.q && members.length === 0 && !list.next ? (
        <EmptyState title="No members yet">People who join this organization appear here.</EmptyState>
      ) : (
        <SoftSection title="Members" footnote="The owner can't be removed or leave until ownership moves to another member. Roles decide what a member can manage here.">
          {(searchable || query) && (
            <SearchField
              label="Search members"
              placeholder={auth.isAdmin ? 'Search by name, email or phone' : 'Search by name or email domain'}
              value={query}
              onChange={(v) => setQuery(v.slice(0, 100))}
              className="sm:max-w-none"
            />
          )}
          {/* Rows that answer another search are not shown as this one's when its read failed. */}
          {!list || stale ? (
            <div className="flex flex-col items-center gap-3">
              <ErrorMessage error={loadError} />
              <Button variant="outline" onClick={() => void load()}>Try again</Button>
            </div>
          ) : members.length === 0 ? (!list.next && (
            <EmptyState
              compact
              title={list.q ? 'No members match' : 'No members yet'}
              action={list.q ? <Button variant="outline" onClick={() => { setQuery(''); setSearch('') }}>Clear search</Button> : undefined}
            >
              {list.q ? 'Try a different name or email domain.' : 'People who join this organization appear here.'}
            </EmptyState>
          )) : (
          <div aria-busy={loading} className={list.q !== search ? 'opacity-60' : undefined}>
            <Tray>
              <SoftList>
                {members.map((m) => {
                  const isEditing = editing === m.user_id
                  const isSelf = m.user_id === myUserId
                  const contact = [m.email ?? m.email_masked, m.phone ?? m.phone_masked].filter(Boolean).join(' · ')
                  return (
                    <div key={m.id}>
                      <SoftListRow
                        title={
                          <span className="flex min-w-0 flex-wrap items-center gap-2">
                            {m.name
                              ? <span title={m.user_id}>{m.name}</span>
                              : <span className="font-mono" title={m.user_id}>{shortId(m.user_id)}</span>}
                            {isSelf && <TintTag tone="blue">You</TintTag>}
                            {m.role === 'owner' && <RoleText role="owner" label="Owner" />}
                            <StatusChip status={m.status} />
                            {m.has_sso_identity && <TintTag>SSO</TintTag>}
                          </span>
                        }
                        subtitle={
                          <span className="flex flex-col gap-1.5">
                            {contact && <span className="break-all font-mono">{contact}</span>}
                            <span className="flex flex-wrap items-center gap-1.5">
                              <RoleList roles={m.roles} custom={m.custom_roles ?? []} />
                              <span>Joined {fmt.date(m.joined_at)}</span>
                            </span>
                          </span>
                        }
                        trailing={!isEditing ? (
                          <RowActions
                            label={m.name || shortId(m.user_id)}
                            qualifySingle
                            actions={[
                              { label: 'Edit roles', allowed: true, onSelect: () => startEdit(m) },
                              // The owner can neither leave nor be removed (the footnote says so).
                              { label: 'Leave', allowed: isSelf && m.role !== 'owner', destructive: true, onSelect: leave },
                              { label: 'Remove member', allowed: !isSelf && m.role !== 'owner', destructive: true, onSelect: () => remove(m) },
                            ]}
                          />
                        ) : <span />}
                      />
                      {isEditing && (
                        <div className="flex flex-col gap-3 pb-3">
                          <RolePicker
                            roles={scopes.roles}
                            value={draft}
                            onChange={setDraft}
                            disabled={saving}
                            customRoles={customRoles}
                            customValue={draftCustom}
                            onCustomChange={setDraftCustom}
                          />
                          <div className="flex items-center gap-2">
                            <Button onClick={() => save(m)} disabled={saving} loading={saving}>Save roles</Button>
                            <Button variant="ghost" onClick={() => setEditing(null)}>Cancel</Button>
                            {canTransfer && m.role !== 'owner' && m.status === 'active' && (
                              <Button variant="outline" onClick={() => makeOwner(m)} className="ms-auto"><Crown /> Make owner</Button>
                            )}
                          </div>
                        </div>
                      )}
                    </div>
                  )
                })}
              </SoftList>
            </Tray>
          </div>
          )}
          {list && !stale && loadError && (
            <div className="flex flex-col items-center gap-3">
              <ErrorMessage error={loadError} />
              <Button variant="outline" onClick={() => void reload()}>Try again</Button>
            </div>
          )}
          {list && !stale && list.next && (
            <div className="flex flex-col items-center gap-3">
              <ErrorMessage error={moreError} />
              <Button variant="outline" onClick={() => void loadMore()} disabled={loading || loadingMore} loading={loadingMore}>Load more</Button>
            </div>
          )}
        </SoftSection>
      )}
      {dialog}
      <ConfirmDialog
        isOpen={!!proofFor}
        title="Change a role that manages the organization?"
        confirmLabel="Save roles"
        danger={false}
        stepUp="console_org_role_change"
        pending={saving}
        error={owner ? proofError : 'Only an owner of the organization can give or take away a role with these permissions.'}
        confirmDisabled={!owner}
        onConfirm={(proof) => { if (proofFor) void save(proofFor, proof) }}
        onCancel={() => setProofFor(null)}
      >
        <p>One of the roles you changed can manage the organization. Confirm it's you to save.</p>
      </ConfirmDialog>
      <ConfirmDialog
        isOpen={!!newOwner}
        title={newOwner ? `Make ${memberName(newOwner)} the owner?` : 'Transfer ownership?'}
        confirmLabel="Transfer ownership"
        stepUp="console_org_transfer"
        pending={transferring}
        error={transferError}
        onConfirm={transfer}
        onCancel={() => setNewOwner(null)}
      >
        <p>They become the owner of the organization. The current owner stays on as an admin and can leave afterwards.</p>
      </ConfirmDialog>
    </div>
  )
}
