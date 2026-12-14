import { Avatar, Box, Chip, Paper, Stack, Typography, useMediaQuery, useTheme } from '@mui/material';
import AccountCircleIcon from '@mui/icons-material/AccountCircle';
import LogoutIcon from '@mui/icons-material/Logout';
import BadgeIcon from '@mui/icons-material/Badge';
import GroupsIcon from '@mui/icons-material/Groups';
import { useAuth } from '../hooks/useAuth';
import { useSignOut } from '../hooks/useSignOut';
import { useT, type TranslationKey } from '../utils/naming';
import { useFactionCatalog } from '../hooks/useFactionCatalog';
import { factionKeyOf } from '../utils/access';
import { NotificationSettingsCard } from '../components/shared/NotificationSettingsCard';
import { InstallAppCard } from '../components/shared/InstallAppCard';
import { McpAccessTokensCard } from '../components/shared/McpAccessTokensCard';
import { MobileNavigationCard } from '../components/shared/MobileNavigationCard';
import { LanguageSelector } from '../components/shared/LanguageSelector';
import { Button } from '../components/shared/ActionButtons';

const ROLE_KEYS: Record<string, TranslationKey> = {
  admin: 'profile.roles.admin',
  warehouse_crew: 'profile.roles.warehouseCrew',
  ash: 'profile.roles.ash',
  faction_leader: 'profile.roles.factionLeader',
  read_only: 'profile.roles.readOnly',
  tenant: 'profile.roles.tenant',
};

export function Profile() {
  const { user } = useAuth();
  const t = useT();
  const signOut = useSignOut();
  const theme = useTheme();
  // Phones have no menu footer, so the profile offers the language and sign-out.
  const isMobile = useMediaQuery(theme.breakpoints.down('md'));
  const role = user?.role?.trim().toLowerCase() ?? '';
  const displayName = user?.name?.trim() || user?.email || t('profile.unknownUser');
  const { factions } = useFactionCatalog();
  const factionLabel = (key: string) => {
    const faction = factions.find((candidate) => factionKeyOf(candidate) === key);
    return faction ? `${faction.eventType} · ${faction.name}` : key;
  };
  const assignedFactions = [...new Set(user?.faction ?? [])].map(factionLabel).sort((left, right) => left.localeCompare(right));

  return (
    <Box sx={{ maxWidth: 720, mx: 'auto' }}>
      <Box sx={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 1, mb: { xs: 2.5, sm: 4 } }}>
        <Typography variant="h4">
          {t('profile.title')}
        </Typography>
        <Box sx={{ display: { xs: 'block', sm: 'none' } }}>
          <InstallAppCard compact />
        </Box>
      </Box>

      <Paper sx={{ overflow: 'hidden' }}>
        <Box
          sx={{
            height: 8,
            bgcolor: 'primary.main',
          }}
        />
        <Box
          sx={{
            display: 'grid',
            gridTemplateColumns: { xs: '64px minmax(0, 1fr)', sm: '80px minmax(0, 1fr)' },
            columnGap: { xs: 2, sm: 3 },
            rowGap: 2,
            p: { xs: 2.5, sm: 4 },
            alignItems: 'center',
          }}
        >
          <Avatar
            sx={{
              width: { xs: 64, sm: 80 },
              height: { xs: 64, sm: 80 },
              bgcolor: 'secondary.main',
              gridRow: { xs: '1', sm: '1 / span 3' },
            }}
          >
            <AccountCircleIcon sx={{ fontSize: { xs: 46, sm: 58 } }} />
          </Avatar>

          <Box sx={{ gridColumn: 2, minWidth: 0 }}>
            <Typography variant="overline" color="text.secondary">
              {t('profile.name')}
            </Typography>
            <Typography variant="h5" sx={{ overflowWrap: 'anywhere' }}>
              {displayName}
            </Typography>
          </Box>

          <Box sx={{ gridColumn: { xs: '1 / -1', sm: '2' }, minWidth: 0 }}>
            <Typography variant="overline" color="text.secondary" sx={{ display: 'block', mb: 0.5 }}>
              {t('profile.role')}
            </Typography>
            <Stack direction="row" useFlexGap sx={{ gap: 0.5, flexWrap: 'wrap' }}>
              {user?.roles.map((assigned) => <Chip key={assigned} icon={<BadgeIcon />} label={t(ROLE_KEYS[assigned])}
                color={assigned === role ? 'primary' : 'default'} variant="outlined" />)}
            </Stack>
          </Box>

          <Box sx={{ gridColumn: { xs: '1 / -1', sm: '2' }, minWidth: 0 }}>
            <Typography variant="overline" color="text.secondary" sx={{ display: 'block', mb: 0.5 }}>
              {t('profile.assignedFactions')}
            </Typography>
            {assignedFactions.length ? (
              <Stack direction="row" spacing={1} useFlexGap sx={{ flexWrap: 'wrap' }}>
                {assignedFactions.map((faction) => (
                  <Chip key={faction} icon={<GroupsIcon />} label={faction} variant="outlined" />
                ))}
              </Stack>
            ) : (
              <Typography color="text.secondary">{t('profile.noAssignedFactions')}</Typography>
            )}
          </Box>
        </Box>
      </Paper>
      <MobileNavigationCard />
      <NotificationSettingsCard />
      <McpAccessTokensCard />
      {isMobile && <Paper variant="outlined" sx={{ mt: 3, p: 2.5 }}>
        <Stack spacing={2}>
          <LanguageSelector />
          <Button variant="outlined" color="error" startIcon={<LogoutIcon />} onClick={signOut}>{t('nav.signOut')}</Button>
        </Stack>
      </Paper>}
    </Box>
  );
}
