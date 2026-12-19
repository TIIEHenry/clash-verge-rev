import { Button, FormControlLabel } from '@mui/material'
import { isValidElement, useState, type ReactNode } from 'react'
import { beforeEach, expect, it, vi } from 'vitest'

import type {
  WebdavSyncInspection,
  WebdavSyncProfile,
  WebdavSyncReport,
} from '@/services/bindings'
import {
  inspectWebdavSync,
  pullWebdavSync,
  pushWebdavSync,
} from '@/services/cmds'
import { showNotice } from '@/services/notice-service'

import { WebdavSyncViewer } from './webdav-sync-viewer'

vi.mock('react', async (importOriginal) => ({
  ...(await importOriginal<typeof import('react')>()),
  useState: vi.fn(),
  useRef: (current: unknown) => ({ current }),
  useEffect: vi.fn(),
  useImperativeHandle: vi.fn(),
}))
vi.mock('ahooks', () => ({ useLockFn: (action: unknown) => action }))
vi.mock('react-i18next', () => ({
  useTranslation: () => ({ t: (key: string) => key }),
}))
vi.mock('@/components/base', () => ({ BaseDialog: 'dialog' }))
vi.mock('@/services/cmds', () => ({
  inspectWebdavSync: vi.fn(),
  pullWebdavSync: vi.fn(),
  pushWebdavSync: vi.fn(),
}))
vi.mock('@/services/notice-service', () => ({
  showNotice: { success: vi.fn(), warning: vi.fn(), error: vi.fn() },
}))

const settings = {
  url: 'https://dav.example.test',
  username: 'first-account',
  remotePath: '/sync',
  allowPrivateHttp: false,
  autoSync: false,
  passwordSet: true,
}
const report: WebdavSyncReport = {
  downloaded: 1,
  uploaded: 0,
  removed: 0,
  savedButNotApplied: false,
  deferred: [],
  message: '',
}
const profile: WebdavSyncProfile = {
  uuid: 'remote-id',
  name: 'Example',
  profileType: 'local',
  source: '',
  supported: true,
  localUid: null,
  reason: null,
  hasProviders: false,
}
const inspection: WebdavSyncInspection = {
  remoteProfiles: [
    profile,
    { ...profile, uuid: 'unsupported-id', supported: false },
  ],
  localProfiles: [
    { ...profile, uuid: '', localUid: 'local-id' },
    { ...profile, localUid: 'managed-id' },
  ],
}

type ActionProps = {
  children: ReactNode
  disabled: boolean
  onClick: () => void
}
type ControlProps = {
  children: ReactNode
  onClose?: () => void
  control?: { props: { checked?: boolean; disabled?: boolean } }
}
const elements = (node: ReactNode): React.ReactElement<ControlProps>[] => {
  if (Array.isArray(node)) return node.flatMap(elements)
  return isValidElement<ControlProps>(node)
    ? [node, ...elements(node.props.children)]
    : []
}

const render = ({
  selectedRemote = [] as string[],
  selectedLocal = [] as string[],
  username = settings.username,
} = {}) => {
  vi.mocked(useState).mockReset()
  for (const state of [
    true,
    settings,
    { ...settings, username, password: null },
    false,
    null,
    inspection,
    null,
    selectedLocal,
    selectedRemote,
  ]) {
    vi.mocked(useState).mockReturnValueOnce([state, vi.fn()])
  }
  return elements(WebdavSyncViewer({}))
}

const action = (view: ReturnType<typeof render>, name: string) =>
  view.find(
    ({ type, props }) =>
      type === Button &&
      props.children === `settings.modals.webdavSync.actions.${name}`,
  )!.props as ActionProps

beforeEach(() => {
  vi.clearAllMocks()
  vi.mocked(pullWebdavSync).mockResolvedValue(report)
  vi.mocked(pushWebdavSync).mockResolvedValue(report)
})

it('disables empty selections and offers only supported, eligible profiles', async () => {
  const view = render()
  const pull = action(view, 'pullSelected')
  const push = action(view, 'enrollPush')
  expect(pull.disabled).toBe(true)
  expect(push.disabled).toBe(true)
  pull.onClick()
  push.onClick()
  expect(pullWebdavSync).not.toHaveBeenCalled()
  expect(pushWebdavSync).not.toHaveBeenCalled()

  const controls = view
    .filter(
      ({ type, props }) =>
        type === FormControlLabel && props.control?.props.checked === false,
    )
    .slice(-4)
  expect(controls.map(({ props }) => props.control?.props.disabled)).toEqual([
    false,
    true,
    false,
    true,
  ])

  action(view, 'pullAll').onClick()
  await vi.waitFor(() => expect(pullWebdavSync).toHaveBeenCalledWith([]))
})

it('passes only selected remote UUIDs and warns when the core has yet to apply', async () => {
  vi.mocked(pullWebdavSync).mockResolvedValue({
    ...report,
    savedButNotApplied: true,
  })
  const pull = action(render({ selectedRemote: ['remote-id'] }), 'pullSelected')
  expect(pull.disabled).toBe(false)
  pull.onClick()
  await vi.waitFor(() =>
    expect(showNotice.warning).toHaveBeenCalledWith(
      'settings.modals.webdavSync.messages.savedButNotApplied',
    ),
  )
  expect(pullWebdavSync).toHaveBeenCalledExactlyOnceWith(['remote-id'])
  expect(showNotice.success).not.toHaveBeenCalled()
})

it('blocks synchronization while the account draft has unsaved changes', () => {
  const view = render({
    username: 'other-account',
    selectedLocal: ['local-id'],
    selectedRemote: ['remote-id'],
  })
  for (const name of [
    'inspect',
    'pullAll',
    'pullSelected',
    'syncAll',
    'enrollPush',
  ]) {
    const button = action(view, name)
    expect(button.disabled).toBe(true)
    button.onClick()
  }
  expect(pullWebdavSync).not.toHaveBeenCalled()
  expect(pushWebdavSync).not.toHaveBeenCalled()
})

it('discards an inspection that completes after closing the dialog', async () => {
  let complete!: (result: WebdavSyncInspection) => void
  vi.mocked(inspectWebdavSync).mockImplementationOnce(
    () =>
      new Promise((resolve) => {
        complete = resolve
      }),
  )
  const view = render()
  const [, setInspection] = vi.mocked(useState).mock.results[5].value
  action(view, 'inspect').onClick()
  expect(inspectWebdavSync).toHaveBeenCalledTimes(1)
  view[0].props.onClose?.()
  complete(inspection)
  await Promise.resolve()
  expect(setInspection).not.toHaveBeenCalledWith(inspection)
})
