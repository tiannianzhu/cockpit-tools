import {
  getCodexQuotaWindows, getCodexSubscriptionBadge, isStandardCodexOAuthAccount,
  type CodexAccount, type CodexQuota, type CodexSessionUsageQuery,
} from '../types/codex';

const businessAliases = ['team', 'business', 'self_serve_business'];

// Generic business accounts can match full seat names. A specific seat cannot match another tier.
function planNames(account: CodexAccount): string[] {
  const plan = account.plan_type?.trim().toLowerCase();
  if (!plan || plan === 'unknown') return [];
  if (businessAliases.includes(plan)) {
    return [...businessAliases, 'self_serve_business_prolite',
      'self_serve_business_pro', 'self_serve_business_promax'];
  }
  if (plan.startsWith('self_serve_business_')) return [plan, ...businessAliases];
  switch (getCodexSubscriptionBadge(account).label) {
    case 'PRO 100': return ['prolite', 'pro_lite', 'pro-100', 'pro_100'];
    case 'PRO 200': return ['pro', 'pro-200', 'pro_200'];
    case 'PRO 500': return ['promax', 'pro_max', 'pro-500', 'pro_500'];
    default: return [plan];
  }
}

// Only plan tags cross SSH. Resolve them against the local account list on each
// query so adding a second matching account also makes old estimates ambiguous.
export function usagePlanOwners(accounts: CodexAccount[]) {
  const owners = new Map<string, string>();
  const ambiguous = new Set<string>();
  for (const account of accounts.filter(isStandardCodexOAuthAccount)) {
    for (const plan of planNames(account)) {
      if (owners.has(plan) && owners.get(plan) !== account.id) ambiguous.add(plan);
      owners.set(plan, account.id);
    }
  }
  for (const plan of ambiguous) owners.delete(plan);
  return owners;
}

export function accountPlanFilter(id: string, owners: Map<string, string>): CodexSessionUsageQuery {
  if (!id) return {};
  if (id === 'unknown') return { usagePlans: [...owners.keys()], excludeUsagePlans: true };
  return { usagePlans: [...owners.keys()].filter(plan => owners.get(plan) === id) };
}

export function weeklyUsageReset(quota?: CodexQuota) {
  return getCodexQuotaWindows(quota).find(w => w.label === 'Weekly' && w.resetTime)?.resetTime;
}

export type UsagePeriod = { fromTimestamp: number; toTimestamp: number };
export type UsageCycle = 'currentWeek' | 'previousWeek';

export function weeklyUsagePeriod(reset: number, cycle: UsageCycle): UsagePeriod {
  const week = 7 * 86400;
  const end = cycle === 'currentWeek' ? reset : reset - week;
  // The shared query includes both endpoints.
  return { fromTimestamp: end - week, toTimestamp: end - 1 };
}

export function usageMinuteInput(date: Date) {
  return new Date(date.getTime() - date.getTimezoneOffset() * 60000).toISOString().slice(0, 16);
}

export function customUsagePeriod(start: string, end: string): UsagePeriod | null {
  const from = new Date(start);
  const to = new Date(end);
  if (!Number.isFinite(from.getTime()) || !Number.isFinite(to.getTime()) || from > to ||
    usageMinuteInput(from) !== start || usageMinuteInput(to) !== end) return null;
  return { fromTimestamp: from.getTime() / 1000, toTimestamp: to.getTime() / 1000 + 59 };
}
