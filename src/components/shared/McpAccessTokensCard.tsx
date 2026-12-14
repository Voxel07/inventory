import { useRef, useState } from 'react';
import {
  Alert, Box, Chip, DialogActions, DialogContent, DialogTitle, Divider, MenuItem, Paper, Stack, TextField,
  ToggleButtonGroup, Typography,
} from '@mui/material';
import AddIcon from '@mui/icons-material/Add';
import ContentCopyIcon from '@mui/icons-material/ContentCopy';
import DeleteOutlineIcon from '@mui/icons-material/DeleteOutlined';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Button, IconButton, ToggleButton } from './ActionButtons';
import { AlertsManager, type AlertsManagerHandle } from './AlertsManager';
import { ConfirmDialog } from './ConfirmDialog';
import { Dialog } from './ClosableDialog';
import { useAuth } from '../../hooks/useAuth';
import { useT, type TranslationKey } from '../../utils/naming';
import { queryKeys } from '../../utils/queryKeys';
import { formatDate, formatDateTime } from '../../utils/dateFormat';
import {
  MCP_AREAS, MCP_CONFIG_FORMATS, MCP_ENDPOINT, createMcpToken, listMcpTokens, mcpClientConfig, revokeMcpToken,
  type McpAccessLevel, type McpArea, type McpConfigFormat, type McpToken,
} from '../../services/mcpTokenService';

const AREA_KEYS: Record<McpArea, TranslationKey> = {
  catalog: 'profile.mcp.areas.catalog',
  assemblies: 'profile.mcp.areas.assemblies',
  stock: 'profile.mcp.areas.stock',
  locations: 'profile.mcp.areas.locations',
  events: 'profile.mcp.areas.events',
  orders: 'profile.mcp.areas.orders',
};
const AREA_HELP_KEYS: Record<McpArea, TranslationKey> = {
  catalog: 'profile.mcp.areaHelp.catalog',
  assemblies: 'profile.mcp.areaHelp.assemblies',
  stock: 'profile.mcp.areaHelp.stock',
  locations: 'profile.mcp.areaHelp.locations',
  events: 'profile.mcp.areaHelp.events',
  orders: 'profile.mcp.areaHelp.orders',
};
const LIFETIMES = [30, 90, 180, 365] as const;
const FORMAT_KEYS: Record<McpConfigFormat, TranslationKey> = {
  json: 'profile.mcp.formats.json',
  cli: 'profile.mcp.formats.cli',
  desktop: 'profile.mcp.formats.desktop',
  codex: 'profile.mcp.formats.codex',
};
const NO_ACCESS = Object.fromEntries(MCP_AREAS.map((area) => [area, 'none'])) as Record<McpArea, McpAccessLevel>;

/** Personal access tokens that let AI agents use the MCP server as this account, limited to chosen areas. */
export function McpAccessTokensCard() {
  const { user } = useAuth();
  // Tenants cannot use MCP; the server refuses their tokens as well.
  if (!user || user.role === 'tenant') return null;
  return <McpAccessTokens userId={user.id} canWrite={user.role !== 'read_only'} />;
}

function McpAccessTokens({ userId, canWrite }: { userId: string; canWrite: boolean }) {
  const t = useT();
  const client = useQueryClient();
  const alerts = useRef<AlertsManagerHandle>(null);
  const tokens = useQuery({ queryKey: queryKeys.mcpTokens(userId), queryFn: listMcpTokens });
  const [creating, setCreating] = useState(false);
  const [created, setCreated] = useState<string | null>(null);
  const [revoking, setRevoking] = useState<McpToken | null>(null);
  const revoke = useMutation({
    mutationFn: (id: string) => revokeMcpToken(id),
    onSuccess: () => {
      setRevoking(null);
      void client.invalidateQueries({ queryKey: queryKeys.mcpTokens(userId) });
      alerts.current?.showAlert('success', t('profile.mcp.revoked'));
    },
    onError: (error) => alerts.current?.showAlert('error', error.message),
  });
  const copy = async (value: string) => {
    try {
      await navigator.clipboard.writeText(value);
      alerts.current?.showAlert('success', t('profile.mcp.copied'));
    } catch {
      alerts.current?.showAlert('error', t('profile.mcp.copyFailed'));
    }
  };

  return (
    <Paper variant="outlined" sx={{ mt: 3, p: 2.5, width: '100%' }}>
      <Stack spacing={1.5}>
        <Typography variant="h6">{t('profile.mcp.title')}</Typography>
        <Typography variant="body2" color="text.secondary">{t('profile.mcp.help')}</Typography>
        <Stack direction="row" spacing={1} sx={{ alignItems: 'center' }}>
          <TextField fullWidth size="small" label={t('profile.mcp.endpoint')} value={MCP_ENDPOINT}
            slotProps={{ htmlInput: { readOnly: true, spellCheck: false } }} />
          <IconButton title={t('profile.mcp.copyEndpoint')} aria-label={t('profile.mcp.copyEndpoint')} onClick={() => void copy(MCP_ENDPOINT)}>
            <ContentCopyIcon />
          </IconButton>
        </Stack>
        <Typography variant="body2">{t('profile.mcp.configEnvHelp')}</Typography>
        <Typography variant="body2" color="text.secondary">{t('profile.mcp.clientHelp')}</Typography>
        <McpConfig secret={null} onCopy={copy} />
        <Divider />
        {tokens.isError && <Alert severity="error">{tokens.error.message}</Alert>}
        {tokens.data?.length === 0 && <Typography color="text.secondary">{t('profile.mcp.none')}</Typography>}
        {tokens.data?.map((token) => (
          <TokenRow key={token.id} token={token} onRevoke={() => setRevoking(token)} />
        ))}
        <Button title={t('profile.mcp.create')} variant="outlined" startIcon={<AddIcon />} sx={{ alignSelf: 'flex-start' }}
          onClick={() => setCreating(true)}>
          {t('profile.mcp.create')}
        </Button>
        <AlertsManager ref={alerts} />
      </Stack>
      {creating && <CreateTokenDialog canWrite={canWrite} onClose={() => setCreating(false)}
        onCreated={(secret) => {
          setCreating(false);
          setCreated(secret);
          void client.invalidateQueries({ queryKey: queryKeys.mcpTokens(userId) });
        }} />}
      {created && <CreatedTokenDialog secret={created} onCopy={copy} onClose={() => setCreated(null)} />}
      <ConfirmDialog open={Boolean(revoking)} title={t('profile.mcp.revokeTitle')}
        message={t('profile.mcp.revokeMessage', { name: revoking?.name ?? '' })}
        actionLabel={t('profile.mcp.revoke')} actionColor="error" pending={revoke.isPending}
        onClose={() => { if (!revoke.isPending) setRevoking(null); }}
        onConfirm={() => { if (revoking) revoke.mutate(revoking.id); }} />
    </Paper>
  );
}

function TokenRow({ token, onRevoke }: { token: McpToken; onRevoke: () => void }) {
  const t = useT();
  return (
    <Box sx={{ display: 'flex', gap: 1, alignItems: 'flex-start' }}>
      <Box sx={{ flex: 1, minWidth: 0 }}>
        <Typography variant="subtitle1" sx={{ overflowWrap: 'anywhere' }}>
          {token.name} <Typography component="span" variant="body2" color="text.secondary" sx={{ fontFamily: 'monospace' }}>{token.prefix}…</Typography>
        </Typography>
        <Stack direction="row" useFlexGap sx={{ gap: 0.5, flexWrap: 'wrap', my: 0.5 }}>
          {token.scopes.map((scope) => {
            const [area, level] = scope.split(':') as [McpArea, 'read' | 'write'];
            return <Chip key={scope} size="small" variant="outlined" color={level === 'write' ? 'warning' : 'default'}
              label={`${t(AREA_KEYS[area])}: ${t(level === 'write' ? 'profile.mcp.write' : 'profile.mcp.read')}`} />;
          })}
        </Stack>
        <Typography variant="body2" color="text.secondary">
          {t('profile.mcp.dates', {
            created: formatDate(token.createdAt),
            expires: formatDate(token.expiresAt),
            used: token.lastUsedAt ? formatDateTime(token.lastUsedAt) : t('profile.mcp.neverUsed'),
          })}
        </Typography>
      </Box>
      <IconButton title={t('profile.mcp.revoke')} aria-label={t('profile.mcp.revoke')} color="error" onClick={onRevoke}>
        <DeleteOutlineIcon />
      </IconButton>
    </Box>
  );
}

function CreateTokenDialog({ canWrite, onClose, onCreated }: { canWrite: boolean; onClose: () => void; onCreated: (secret: string) => void }) {
  const t = useT();
  const [name, setName] = useState('');
  const [access, setAccess] = useState<Record<McpArea, McpAccessLevel>>({ ...NO_ACCESS, catalog: 'read', assemblies: 'read', stock: 'read' });
  const [lifetime, setLifetime] = useState<number>(90);
  const scopes = MCP_AREAS.filter((area) => access[area] !== 'none').map((area) => `${area}:${access[area]}`);
  const create = useMutation({
    mutationFn: () => createMcpToken({ name: name.trim(), scopes, expiresInDays: lifetime }),
    onSuccess: (result) => onCreated(result.secret),
  });
  const valid = name.trim() !== '' && scopes.length > 0;

  return (
    <Dialog open onClose={() => { if (!create.isPending) onClose(); }} fullWidth maxWidth="sm">
      <DialogTitle>{t('profile.mcp.createTitle')}</DialogTitle>
      <DialogContent>
        <Stack spacing={2} sx={{ pt: 1 }}>
          <TextField size="small" label={t('profile.mcp.name')} value={name} autoFocus required disabled={create.isPending}
            helperText={t('profile.mcp.nameHelp')} slotProps={{ htmlInput: { maxLength: 100 } }}
            onChange={(event) => setName(event.target.value)} />
          <Typography variant="subtitle2">{t('profile.mcp.access')}</Typography>
          {!canWrite && <Alert severity="info">{t('profile.mcp.readOnlyAccount')}</Alert>}
          {MCP_AREAS.map((area) => (
            <Box key={area} sx={{ display: 'flex', alignItems: 'center', gap: 2, flexWrap: 'wrap' }}>
              <Box sx={{ flex: '1 1 220px', minWidth: 0 }}>
                <Typography>{t(AREA_KEYS[area])}</Typography>
                <Typography variant="body2" color="text.secondary">{t(AREA_HELP_KEYS[area])}</Typography>
              </Box>
              <ToggleButtonGroup size="small" exclusive value={access[area]} disabled={create.isPending}
                aria-label={t('profile.mcp.accessFor', { area: t(AREA_KEYS[area]) })}
                onChange={(_, level: McpAccessLevel | null) => { if (level) setAccess((current) => ({ ...current, [area]: level })); }}>
                <ToggleButton title={t('profile.mcp.noAccess')} value="none">{t('profile.mcp.noAccess')}</ToggleButton>
                <ToggleButton title={t('profile.mcp.read')} value="read">{t('profile.mcp.read')}</ToggleButton>
                {canWrite && <ToggleButton title={t('profile.mcp.writeHelp')} value="write">{t('profile.mcp.write')}</ToggleButton>}
              </ToggleButtonGroup>
            </Box>
          ))}
          <Typography variant="body2" color="text.secondary">{t('profile.mcp.roleStillApplies')}</Typography>
          <TextField select size="small" label={t('profile.mcp.lifetime')} value={lifetime} disabled={create.isPending}
            onChange={(event) => setLifetime(Number(event.target.value))}>
            {LIFETIMES.map((days) => <MenuItem key={days} value={days}>{t('profile.mcp.days', { days })}</MenuItem>)}
          </TextField>
          {scopes.length === 0 && <Alert severity="warning">{t('profile.mcp.chooseAccess')}</Alert>}
          {create.isError && <Alert severity="error">{create.error.message}</Alert>}
        </Stack>
      </DialogContent>
      <DialogActions>
        <Button title={t('common.cancel')} onClick={onClose} disabled={create.isPending}>{t('common.cancel')}</Button>
        <Button title={t('profile.mcp.create')} variant="contained" disabled={!valid || create.isPending} onClick={() => create.mutate()}>
          {t('profile.mcp.create')}
        </Button>
      </DialogActions>
    </Dialog>
  );
}

function CreatedTokenDialog({ secret, onCopy, onClose }: { secret: string; onCopy: (value: string) => Promise<void>; onClose: () => void }) {
  const t = useT();
  return (
    <Dialog open onClose={onClose} fullWidth maxWidth="sm">
      <DialogTitle>{t('profile.mcp.createdTitle')}</DialogTitle>
      <DialogContent>
        <Stack spacing={2} sx={{ pt: 1 }}>
          <Alert severity="warning">{t('profile.mcp.shownOnce')}</Alert>
          <Stack direction="row" spacing={1} sx={{ alignItems: 'center' }}>
            <TextField fullWidth size="small" label={t('profile.mcp.secret')} value={secret}
              slotProps={{ htmlInput: { readOnly: true, spellCheck: false, style: { fontFamily: 'monospace' } } }}
              onFocus={(event) => event.target.select()} />
            <IconButton title={t('profile.mcp.copySecret')} aria-label={t('profile.mcp.copySecret')} onClick={() => void onCopy(secret)}>
              <ContentCopyIcon />
            </IconButton>
          </Stack>
          <Typography variant="body2">{t('profile.mcp.configHelp')}</Typography>
          <McpConfig secret={secret} onCopy={onCopy} />
        </Stack>
      </DialogContent>
      <DialogActions>
        <Button title={t('common.close')} variant="contained" onClick={onClose}>{t('common.close')}</Button>
      </DialogActions>
    </Dialog>
  );
}

/** The complete client settings in a chosen format, ready to copy; without a secret the token comes from the environment. */
function McpConfig({ secret, onCopy }: { secret: string | null; onCopy: (value: string) => Promise<void> }) {
  const t = useT();
  const [format, setFormat] = useState<McpConfigFormat>('json');
  const config = mcpClientConfig(format, secret);
  return (
    <Stack spacing={1}>
      <ToggleButtonGroup size="small" exclusive value={format} aria-label={t('profile.mcp.configFormat')}
        onChange={(_, value: McpConfigFormat | null) => { if (value) setFormat(value); }}>
        {MCP_CONFIG_FORMATS.map((value) => (
          <ToggleButton key={value} title={t(FORMAT_KEYS[value])} value={value}>{t(FORMAT_KEYS[value])}</ToggleButton>
        ))}
      </ToggleButtonGroup>
      <Box sx={{ position: 'relative' }}>
        <Box component="pre" sx={{ m: 0, p: 1.5, pr: 6, bgcolor: 'action.hover', borderRadius: 1, overflowX: 'auto', fontSize: 13,
          whiteSpace: format === 'cli' ? 'pre-wrap' : 'pre', overflowWrap: 'anywhere' }}>{config}</Box>
        <IconButton title={t('profile.mcp.copyConfig')} aria-label={t('profile.mcp.copyConfig')} size="small"
          sx={{ position: 'absolute', top: 6, right: 6 }} onClick={() => void onCopy(config)}>
          <ContentCopyIcon fontSize="small" />
        </IconButton>
      </Box>
    </Stack>
  );
}
