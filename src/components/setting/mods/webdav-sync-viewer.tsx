import {
  Alert,
  Button,
  Checkbox,
  Divider,
  FormControlLabel,
  LinearProgress,
  List,
  ListItem,
  ListItemText,
  Stack,
  Switch,
  TextField,
  Typography,
} from '@mui/material'
import { useLockFn } from 'ahooks'
import {
  useEffect,
  useImperativeHandle,
  useRef,
  useState,
  type Ref,
} from 'react'
import { useTranslation } from 'react-i18next'

import { BaseDialog, DialogRef } from '@/components/base'
import type {
  WebdavSyncInspection,
  WebdavSyncProfile,
  WebdavSyncSettings,
  WebdavSyncSettingsInput_Serialize as SettingsDraft,
  WebdavSyncStatus,
} from '@/services/bindings'
import {
  getWebdavSyncSettings,
  getWebdavSyncStatus,
  inspectWebdavSync,
  pullWebdavSync,
  pushWebdavSync,
  saveWebdavSyncSettings,
  syncWebdavSync,
} from '@/services/cmds'
import { mutate } from '@/services/mutate'
import { errorDetail, showNotice } from '@/services/notice-service'
import type { TranslationKey } from '@/types/generated/i18n-keys'

type SyncAction = 'pullAll' | 'pullSelected' | 'push' | 'sync'
type Operation = 'save' | 'inspect' | SyncAction

const reasonKeys = new Map<string, TranslationKey>([
  ['UnsupportedType', 'settings.modals.webdavSync.reasons.unsupportedType'],
  [
    'AgeDecryptionUnavailable',
    'settings.modals.webdavSync.reasons.ageDecryptionUnavailable',
  ],
  ['InvalidSnapshot', 'settings.modals.webdavSync.reasons.invalidSnapshot'],
  [
    'ServiceProviderSeedUnavailable',
    'settings.modals.webdavSync.reasons.serviceProviderSeedUnavailable',
  ],
  [
    'UnlinkedLocalProfile',
    'settings.modals.webdavSync.reasons.unlinkedLocalProfile',
  ],
  [
    'UnreadableRemoteProfile',
    'settings.modals.webdavSync.reasons.unreadableRemoteProfile',
  ],
  [
    'InvalidProfileFilename',
    'settings.modals.webdavSync.reasons.invalidProfileFilename',
  ],
  [
    'MissingRemoteProfile',
    'settings.modals.webdavSync.reasons.missingRemoteProfile',
  ],
  [
    'AmbiguousLocalBinding',
    'settings.modals.webdavSync.reasons.ambiguousLocalBinding',
  ],
  [
    'RemoteIdentityConflict',
    'settings.modals.webdavSync.reasons.remoteIdentityConflict',
  ],
  [
    'DuplicateLocalEnrollment',
    'settings.modals.webdavSync.reasons.duplicateLocalEnrollment',
  ],
  [
    'LocalIdentityChanged',
    'settings.modals.webdavSync.reasons.localIdentityChanged',
  ],
])

const profileTypeKeys = new Map<string, TranslationKey>([
  ['File', 'settings.modals.webdavSync.profileTypes.file'],
  ['local', 'settings.modals.webdavSync.profileTypes.file'],
  ['Url', 'settings.modals.webdavSync.profileTypes.subscription'],
  ['remote', 'settings.modals.webdavSync.profileTypes.subscription'],
  ['External', 'settings.modals.webdavSync.profileTypes.external'],
])

const toDraft = (settings: WebdavSyncSettings): SettingsDraft => ({
  url: settings.url,
  username: settings.username,
  remotePath: settings.remotePath,
  allowPrivateHttp: settings.allowPrivateHttp,
  autoSync: settings.autoSync,
  password: null,
})

const formatTime = (value?: string | null) => {
  if (!value || !/^\d+$/.test(value)) return ''
  const time = new Date(Number(value))
  return Number.isNaN(time.getTime()) ? '' : time.toLocaleString()
}

export function WebdavSyncViewer({ ref }: { ref?: Ref<DialogRef> }) {
  const { t } = useTranslation()
  const [open, setOpen] = useState(false)
  const [settings, setSettings] = useState<WebdavSyncSettings | null>(null)
  const [draft, setDraft] = useState<SettingsDraft | null>(null)
  const [loadFailed, setLoadFailed] = useState(false)
  const [status, setStatus] = useState<WebdavSyncStatus | null>(null)
  const [inspection, setInspection] = useState<WebdavSyncInspection | null>(
    null,
  )
  const [operation, setOperation] = useState<Operation | null>(null)
  const [selectedLocal, setSelectedLocal] = useState<string[]>([])
  const [selectedRemote, setSelectedRemote] = useState<string[]>([])
  const sessionRef = useRef(0)

  const busy = operation !== null
  const saving = operation === 'save'
  const dirty =
    !!draft &&
    !!settings &&
    (draft.url !== settings.url ||
      draft.username !== settings.username ||
      draft.remotePath !== settings.remotePath ||
      draft.allowPrivateHttp !== settings.allowPrivateHttp ||
      draft.autoSync !== settings.autoSync ||
      draft.password !== null)
  const canOperate = open && !busy && !dirty && Boolean(settings?.url)
  const deferred = status?.deferred ?? []
  const lastSuccess = formatTime(status?.lastSuccessAt)

  const clearInspection = () => {
    setInspection(null)
    setSelectedLocal([])
    setSelectedRemote([])
  }

  const close = () => {
    sessionRef.current += 1
    setOpen(false)
    setSettings(null)
    setDraft(null)
    setLoadFailed(false)
    setStatus(null)
    clearInspection()
  }

  useImperativeHandle(ref, () => ({
    open: () => setOpen(true),
    close,
  }))

  useEffect(
    () => () => {
      sessionRef.current += 1
    },
    [],
  )

  useEffect(() => {
    if (!open || settings || loadFailed || saving) return
    const startedFor = sessionRef.current
    void getWebdavSyncSettings()
      .then((next) => {
        if (sessionRef.current !== startedFor) return
        setSettings(next)
        setDraft(toDraft(next))
      })
      .catch((error) => {
        if (sessionRef.current !== startedFor) return
        setLoadFailed(true)
        showNotice.error(errorDetail(error))
      })
  }, [open, settings, loadFailed, saving])

  useEffect(() => {
    if (!open || !settings?.url || dirty || busy) return
    let active = true
    let reading = false
    const startedFor = sessionRef.current
    const refresh = async () => {
      if (reading) return
      reading = true
      try {
        const next = await getWebdavSyncStatus()
        if (active && sessionRef.current === startedFor) setStatus(next)
      } catch {
        // A status read does not change the result of an operation.
      } finally {
        reading = false
      }
    }

    void refresh()
    const timer = window.setInterval(() => void refresh(), 3000)
    return () => {
      active = false
      window.clearInterval(timer)
    }
  }, [open, settings, dirty, busy])

  const edit = (patch: Partial<SettingsDraft>) => {
    setDraft((current) => (current ? { ...current, ...patch } : current))
    clearInspection()
  }

  const localizeReason = (reason: string) => {
    const key = reasonKeys.get(reason)
    return key ? t(key) : reason
  }

  const perform = useLockFn(async (kind: Operation) => {
    if (kind === 'save' ? !draft || !dirty || busy : !canOperate) return
    if (kind === 'pullSelected' && selectedRemote.length === 0) return
    if (kind === 'push' && selectedLocal.length === 0) return

    const startedFor = sessionRef.current
    if (kind === 'inspect') clearInspection()
    setOperation(kind)
    try {
      if (kind === 'save') {
        if (!draft) return
        const result = await mutate(() => saveWebdavSyncSettings(draft), {
          id: 'webdav-sync',
          errorNotice: false,
        })
        if (sessionRef.current === startedFor && result.ok) {
          setStatus(null)
          setSettings(result.value)
          setDraft(toDraft(result.value))
          showNotice.success('settings.modals.webdavSync.messages.saved')
        }
      } else if (kind === 'inspect') {
        const result = await inspectWebdavSync()
        if (sessionRef.current === startedFor) setInspection(result)
      } else {
        const invoke =
          kind === 'pullAll' || kind === 'pullSelected'
            ? () => pullWebdavSync(kind === 'pullAll' ? [] : selectedRemote)
            : kind === 'push'
              ? () => pushWebdavSync(selectedLocal)
              : syncWebdavSync
        const result = await mutate(invoke, {
          id: 'webdav-sync',
          errorNotice: false,
        })
        if (sessionRef.current !== startedFor || !result.ok) return
        if (result.value.savedButNotApplied) {
          showNotice.warning(
            'settings.modals.webdavSync.messages.savedButNotApplied',
          )
        } else if (result.value.deferred.length) {
          showNotice.warning('settings.modals.webdavSync.messages.deferred')
        } else {
          showNotice.success('settings.modals.webdavSync.messages.completed')
        }
      }
    } catch (error) {
      if (sessionRef.current !== startedFor) return
      showNotice.error(
        kind === 'save'
          ? 'settings.modals.webdavSync.messages.saveFailed'
          : 'settings.modals.webdavSync.messages.failed',
        { error: localizeReason(errorDetail(error)) },
      )
    } finally {
      if (sessionRef.current === startedFor && kind !== 'inspect') {
        clearInspection()
      }
      setOperation(null)
    }
  })

  const localizeProfileType = (profileType: string) => {
    const key = profileTypeKeys.get(profileType)
    return key ? t(key) : profileType
  }

  const renderProfiles = (profiles: WebdavSyncProfile[], remote: boolean) => {
    const selected = remote ? selectedRemote : selectedLocal
    const setSelected = remote ? setSelectedRemote : setSelectedLocal
    return (
      <List dense disablePadding>
        {profiles.map((profile) => {
          const id = remote ? profile.uuid : profile.localUid
          const selectable =
            Boolean(id) && profile.supported && (remote || !profile.uuid)
          const secondary = profile.reason
            ? localizeReason(profile.reason)
            : !profile.supported
              ? t('settings.modals.webdavSync.inspection.unsupported')
              : !remote && profile.uuid
                ? t('settings.modals.webdavSync.inspection.managed')
                : localizeProfileType(profile.profileType)
          return (
            <ListItem
              key={id || profile.name}
              disableGutters
              sx={{ overflowWrap: 'anywhere' }}
            >
              <FormControlLabel
                sx={{ m: 0 }}
                control={
                  <Checkbox
                    size="small"
                    checked={Boolean(id && selected.includes(id))}
                    disabled={!canOperate || !selectable}
                    onChange={(_, checked) => {
                      if (!id) return
                      setSelected((current) =>
                        checked
                          ? [...current, id]
                          : current.filter((item) => item !== id),
                      )
                    }}
                  />
                }
                disableTypography
                label={
                  <Stack component="span">
                    <Typography variant="body2" component="span">
                      {profile.name || id}
                    </Typography>
                    <Typography
                      variant="caption"
                      component="span"
                      color="text.secondary"
                    >
                      {secondary}
                    </Typography>
                  </Stack>
                }
              />
            </ListItem>
          )
        })}
      </List>
    )
  }

  return (
    <BaseDialog
      open={open}
      title={t('settings.modals.webdavSync.title')}
      contentSx={{
        width: { xs: 380, sm: 600 },
        maxWidth: '100%',
        boxSizing: 'border-box',
      }}
      okBtn={t('shared.actions.save')}
      cancelBtn={t('shared.actions.close')}
      onOk={() => void perform('save')}
      disableOk={!dirty}
      loading={saving}
      onCancel={close}
      onClose={close}
    >
      <Stack spacing={2} sx={{ pt: 2 }}>
        {loadFailed && (
          <Alert severity="error">
            {t('settings.modals.webdavSync.messages.loadFailed')}
          </Alert>
        )}
        {!draft && !loadFailed && <LinearProgress />}
        {draft && (
          <Stack spacing={1.25}>
            <TextField
              size="small"
              label={t('settings.modals.webdavSync.fields.url')}
              value={draft.url}
              onChange={(event) => edit({ url: event.target.value })}
              disabled={busy}
              fullWidth
            />
            <TextField
              size="small"
              label={t('settings.modals.webdavSync.fields.username')}
              value={draft.username}
              onChange={(event) => edit({ username: event.target.value })}
              disabled={busy}
              fullWidth
            />
            <TextField
              size="small"
              label={t('settings.modals.webdavSync.fields.remotePath')}
              value={draft.remotePath}
              onChange={(event) => edit({ remotePath: event.target.value })}
              disabled={busy}
              fullWidth
            />
            <Stack direction="row" spacing={1} sx={{ alignItems: 'center' }}>
              <TextField
                size="small"
                type="password"
                label={t('settings.modals.webdavSync.fields.password')}
                value={draft.password ?? ''}
                placeholder={
                  draft.password === null && settings?.passwordSet
                    ? t('settings.modals.webdavSync.fields.passwordSet')
                    : ''
                }
                helperText={
                  draft.password === ''
                    ? t('settings.modals.webdavSync.fields.passwordWillClear')
                    : undefined
                }
                onChange={(event) =>
                  edit({ password: event.target.value || null })
                }
                disabled={busy}
                fullWidth
              />
              <Button
                size="small"
                color="inherit"
                disabled={
                  busy || !settings?.passwordSet || draft.password === ''
                }
                onClick={() => edit({ password: '' })}
              >
                {t('settings.modals.webdavSync.actions.clearPassword')}
              </Button>
            </Stack>
            <FormControlLabel
              control={
                <Switch
                  checked={draft.allowPrivateHttp}
                  onChange={(event) =>
                    edit({ allowPrivateHttp: event.target.checked })
                  }
                  disabled={busy}
                />
              }
              label={t('settings.modals.webdavSync.fields.allowPrivateHttp')}
            />
            <FormControlLabel
              control={
                <Switch
                  checked={draft.autoSync}
                  slotProps={{
                    input: { 'aria-describedby': 'webdav-auto-sync-help' },
                  }}
                  onChange={(event) => edit({ autoSync: event.target.checked })}
                  disabled={busy}
                />
              }
              label={t('settings.modals.webdavSync.fields.autoSync')}
            />
            <Typography
              id="webdav-auto-sync-help"
              variant="caption"
              color="text.secondary"
            >
              {t('settings.modals.webdavSync.fields.autoSyncCompatibility')}
            </Typography>
          </Stack>
        )}

        {dirty && (
          <Alert severity="info">
            {t('settings.modals.webdavSync.messages.saveBeforeSync')}
          </Alert>
        )}
        {!dirty && status && (
          <Alert
            severity={
              status.lastError ? 'error' : status.busy ? 'info' : 'success'
            }
          >
            {status.lastError
              ? localizeReason(status.lastError)
              : status.busy
                ? t('settings.modals.webdavSync.status.running')
                : status.pendingPush
                  ? t('settings.modals.webdavSync.status.pending')
                  : t('settings.modals.webdavSync.status.ready')}
            {lastSuccess && !status.lastError ? ` · ${lastSuccess}` : ''}
          </Alert>
        )}

        {!dirty && deferred.length > 0 && (
          <Alert severity="warning">
            <Typography variant="body2">
              {t('settings.modals.webdavSync.status.deferred', {
                count: deferred.length,
              })}
            </Typography>
            <List dense disablePadding>
              {deferred.slice(0, 4).map((item) => (
                <ListItem key={`${item.uuid}:${item.name}`} disableGutters>
                  <ListItemText
                    primary={item.name || item.uuid}
                    secondary={localizeReason(item.reason)}
                    sx={{ overflowWrap: 'anywhere' }}
                  />
                </ListItem>
              ))}
            </List>
          </Alert>
        )}

        <Stack direction="row" spacing={1} useFlexGap sx={{ flexWrap: 'wrap' }}>
          <Button
            size="small"
            variant="outlined"
            onClick={() => void perform('inspect')}
            loading={operation === 'inspect'}
            disabled={!canOperate}
          >
            {t('settings.modals.webdavSync.actions.inspect')}
          </Button>
          <Button
            size="small"
            variant="outlined"
            onClick={() => void perform('pullAll')}
            loading={operation === 'pullAll'}
            disabled={!canOperate}
          >
            {t('settings.modals.webdavSync.actions.pullAll')}
          </Button>
          <Button
            size="small"
            variant="outlined"
            onClick={() => void perform('sync')}
            loading={operation === 'sync'}
            disabled={!canOperate}
          >
            {t('settings.modals.webdavSync.actions.syncAll')}
          </Button>
        </Stack>

        {inspection && (
          <Stack spacing={2}>
            <Divider />
            <Stack spacing={0.5}>
              <Stack
                direction="row"
                sx={{ alignItems: 'center', justifyContent: 'space-between' }}
              >
                <Typography variant="subtitle2" component="h3">
                  {t('settings.modals.webdavSync.inspection.remote', {
                    count: inspection.remoteProfiles.length,
                  })}
                </Typography>
                <Button
                  size="small"
                  variant="contained"
                  onClick={() => void perform('pullSelected')}
                  loading={operation === 'pullSelected'}
                  disabled={!canOperate || selectedRemote.length === 0}
                >
                  {t('settings.modals.webdavSync.actions.pullSelected', {
                    count: selectedRemote.length,
                  })}
                </Button>
              </Stack>
              {renderProfiles(inspection.remoteProfiles, true)}
            </Stack>
            <Stack spacing={0.5}>
              <Stack
                direction="row"
                sx={{ alignItems: 'center', justifyContent: 'space-between' }}
              >
                <Typography variant="subtitle2" component="h3">
                  {t('settings.modals.webdavSync.inspection.local', {
                    count: inspection.localProfiles.length,
                  })}
                </Typography>
                <Button
                  size="small"
                  variant="contained"
                  onClick={() => void perform('push')}
                  loading={operation === 'push'}
                  disabled={!canOperate || selectedLocal.length === 0}
                >
                  {t('settings.modals.webdavSync.actions.enrollPush', {
                    count: selectedLocal.length,
                  })}
                </Button>
              </Stack>
              {inspection.localProfiles.some(
                (profile) =>
                  profile.supported && profile.localUid && !profile.uuid,
              ) && (
                <Typography variant="caption" color="text.secondary">
                  {t('settings.modals.webdavSync.inspection.enrollHint')}
                </Typography>
              )}
              {renderProfiles(inspection.localProfiles, false)}
            </Stack>
          </Stack>
        )}
      </Stack>
    </BaseDialog>
  )
}
