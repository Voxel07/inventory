import { MovementReversalButton } from '../operations/MovementReversalButton';
import {
    Table,
    TableBody,
    TableCell,
    TableContainer,
    TableHead,
    TableRow,
    Paper,
    Chip,
    Skeleton,
    Typography,
    Box,
    Stack,
    Tooltip,
    useMediaQuery,
    useTheme,
} from '@mui/material';
import type { StockTransaction, User } from '../../types';
import { formatStatus } from '../../utils/formatters';
import { formatDate, formatDateTime } from '../../utils/dateFormat';
import { useT } from '../../utils/naming';
import { Link } from 'react-router-dom';

interface Props {
    transactions: StockTransaction[] | undefined;
    users?: User[] | undefined;
    isLoading: boolean;
}

export function TransactionHistory({ transactions, users, isLoading }: Props) {
    const t = useT();
    const theme = useTheme();
    const isMobile = useMediaQuery(theme.breakpoints.down('sm'));
    if (isLoading) {
        return (
            <Paper sx={{ p: 2 }}>
                {Array.from({ length: 5 }).map((_, i) => (
                    <Skeleton key={i} height={48} />
                ))}
            </Paper>
        );
    }

    if (!transactions?.length) {
        return (
            <Paper sx={{ p: 4, textAlign: 'center' }}>
                <Typography color="text.secondary">{t('lists.transactionHistory.noTransactionsFound')}</Typography>
            </Paper>
        );
    }

    function getUserName(tx: StockTransaction) {
        const expandedUser = tx.expand?.userId;
        if (expandedUser) {
            return expandedUser.name?.trim() || tx.userId || '—';
        }
        const foundUser = users?.find((u) => u.id === tx.userId);
        return foundUser ? foundUser.name?.trim() || foundUser.email?.trim() || tx.userId : tx.userId || '—';
    }

    function actorCell(tx: StockTransaction) {
        if (tx.channel !== 'mcp') return getUserName(tx);
        return (
            <Box component="span" sx={{ display: 'inline-flex', alignItems: 'center', gap: 0.75 }}>
                {getUserName(tx)}
                <Tooltip title={tx.mcpTokenName ? t('lists.transactionHistory.viaMcpToken', { name: tx.mcpTokenName }) : t('lists.transactionHistory.viaMcpSignIn')}>
                    <Chip size="small" variant="outlined" label={t('lists.transactionHistory.viaMcp')} sx={{ height: 18, fontSize: '0.65rem' }} />
                </Tooltip>
            </Box>
        );
    }

    function reversalActor(tx: StockTransaction) {
        return tx.reversedBy ? <Typography variant="caption" color="text.secondary">{t('review.reversedBy', { name: tx.reversedBy.name })}</Typography> : null;
    }

    function assetChip(tx: StockTransaction) {
        const asset = tx.expand?.assetInstanceId;
        if (!asset) return null;
        return (
            <Chip
                size="small"
                variant="outlined"
                label={[asset.assetCode, asset.serialNumber && `SN ${asset.serialNumber}`].filter(Boolean).join(' · ')}
                sx={{ height: 20, fontSize: '0.7rem', color: 'text.primary', borderColor: 'divider' }}
            />
        );
    }

    const transactionColor = (type: StockTransaction['transactionType']): 'warning' | 'info' | 'success' | 'error' => {
        if (type === 'checkout') return 'warning';
        if (type === 'added') return 'info';
        if (type === 'written_off') return 'error';
        return 'success';
    };

    function orderChip(tx: StockTransaction, compact = false) {
        const compactSx = compact ? {
            height: 20,
            flexShrink: 0,
            fontSize: '0.7rem',
            '& .MuiChip-label': { px: 0.75 },
        } : undefined;
        if (!tx.orderId) {
            if (!tx.eventType || !tx.faction) return null;
            return (
                <Chip
                    size="small"
                    variant="outlined"
                    label={`${tx.eventType} · ${tx.faction}`}
                    sx={compactSx}
                />
            );
        }
        const order = tx.expand?.order;
        return (
            <Chip
                component={Link}
                clickable
                to={order?.kind === 'general' ? `/orders?pickupOrder=${tx.orderId}&pickupKind=general` : `/orders/faction/${tx.orderId}`}
                size="small"
                variant="outlined"
                color="primary"
                label={order?.orderCode ?? t('lists.transactionHistory.factionList')}
                sx={compactSx}
            />
        );
    }

    function eventLink(tx: StockTransaction) {
        const event = tx.expand?.eventOccurrence;
        if (!event) return null;
        return <Box sx={{ minWidth: 140 }}>
            <Typography component={Link} to={`/events/${event.id}`} variant="body2" sx={{ color: 'primary.main', display: 'block' }}>{event.name}</Typography>
            <Typography variant="caption" color="text.secondary" sx={{ display: 'block', whiteSpace: 'nowrap' }}>{event.eventType} · {formatDate(event.startDate)}</Typography>
        </Box>;
    }

    if (isMobile) return (
        <Stack spacing={1.25}>
            {transactions.map((tx) => (
                <Paper key={tx.id} sx={{ p: 2 }}>
                    <Box sx={{ display: 'flex', justifyContent: 'space-between', gap: 1, alignItems: 'flex-start' }}>
                        <Box sx={{ minWidth: 0 }}>
                            <Typography sx={{ fontWeight: 700, overflowWrap: 'anywhere' }}>{tx.itemName}</Typography>
                            {assetChip(tx)}
                            <Typography variant="caption" color="text.secondary">
                                {formatDateTime(tx.timestamp)} · {actorCell(tx)}
                            </Typography>
                        </Box>
                        <Chip label={formatStatus(tx.transactionType)} color={transactionColor(tx.transactionType)} size="small" />
                    </Box>
                    <Box sx={{ display: 'flex', justifyContent: 'space-between', gap: 2, mt: 1.5 }}>
                        <Box><Typography variant="body2" color="text.secondary">{tx.reason}{tx.notes ? ` · ${tx.notes}` : ''}</Typography>{reversalActor(tx)}</Box><MovementReversalButton movement={tx} />
                        <Typography variant="h6" sx={{ flexShrink: 0 }}>× {tx.quantityChanged}</Typography>
                    </Box>
                    {(orderChip(tx, true) || eventLink(tx)) && <Box sx={{ mt: 1, display: 'flex', flexWrap: 'wrap', gap: 2 }}>
                        {orderChip(tx, true) && <Box>
                            <Typography variant="caption" color="text.secondary" sx={{ display: 'block' }}>{t('lists.transactionHistory.order')}</Typography>
                            {orderChip(tx, true)}
                        </Box>}
                        {eventLink(tx) && <Box>
                            <Typography variant="caption" color="text.secondary" sx={{ display: 'block' }}>{t('lists.transactionHistory.event')}</Typography>
                            {eventLink(tx)}
                        </Box>}
                    </Box>}
                </Paper>
            ))}
        </Stack>
    );

    return (
        <TableContainer component={Paper} sx={{ overflowX: 'auto' }}>
            <Table size="small">
                <TableHead>
                    <TableRow>
                        <TableCell>{t('common.date')}</TableCell>
                        <TableCell>{t('common.item')}</TableCell>
                        <TableCell>{t('common.type')}</TableCell>
                        <TableCell>{t('common.user')}</TableCell>
                        <TableCell align="right">{t('common.quantity')}</TableCell>
                        <TableCell>{t('common.reason')}</TableCell>
                        <TableCell>{t('lists.transactionHistory.order')}</TableCell>
                        <TableCell>{t('lists.transactionHistory.event')}</TableCell>
                        <TableCell>{t('common.notes')}</TableCell>
                    </TableRow>
                </TableHead>
                <TableBody>
                    {transactions.map((tx) => (
                        <TableRow key={tx.id} hover>
                            <TableCell sx={{ whiteSpace: 'nowrap' }}>{formatDateTime(tx.timestamp)}</TableCell>
                            <TableCell>
                                <Stack spacing={0.5} sx={{ alignItems: 'flex-start' }}>
                                    <span>{tx.itemName}</span>
                                    {assetChip(tx)}
                                </Stack>
                            </TableCell>
                            <TableCell>
                                <Chip
                                    label={formatStatus(tx.transactionType)}
                                    color={transactionColor(tx.transactionType)}
                                    size="small"
                                />
                            </TableCell>
                            <TableCell>{actorCell(tx)}</TableCell>
                            <TableCell align="right">{tx.quantityChanged}</TableCell>
                            <TableCell>{tx.reason}</TableCell>
                            <TableCell>{orderChip(tx, true) ?? '—'}</TableCell>
                            <TableCell>{eventLink(tx) ?? '—'}</TableCell>
                            <TableCell>{tx.notes}{reversalActor(tx)}<MovementReversalButton movement={tx} /></TableCell>
                        </TableRow>
                    ))}
                </TableBody>
            </Table>
        </TableContainer>
    );
}
