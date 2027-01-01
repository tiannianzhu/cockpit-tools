import type {
  CodexSessionUsageQuery, CodexSessionUsageBreakdownRow as Row, CodexSessionUsageReport as Report,
  CodexSessionUsageSyncResult as SyncResult,
} from '../types/codex';

type SyncOptions = { rebuild?: boolean; query?: CodexSessionUsageQuery };

export interface SessionUsageSource {
  querySessionUsage: (query: CodexSessionUsageQuery) => Promise<Report>;
  syncSessionUsage: (options: SyncOptions) => Promise<SyncResult>;
}

type Host = SessionUsageSource & { id: string; name: string };
type HostOptions = Pick<Report, 'instances' | 'modelOptions' | 'projectOptions' | 'projectsPending'>;

export function getCompleteSessionUsageCost(report: Report | null) {
  // The backend sum includes only models with known prices.
  if (report?.byModel.some(row => row.estimatedCostUsd == null)) return undefined;
  return report?.totals.estimatedCostUsd;
}

export function mergeUsageRows(rows: Row[]) {
  const result = new Map<string, Row>();
  for (const row of rows) {
    const existing = result.get(row.key);
    if (!existing) {
      result.set(row.key, { ...row });
      continue;
    }
    for (const field of ['requestCount', 'inputTokens', 'cachedInputTokens', 'outputTokens', 'totalTokens'] as const) {
      existing[field] += row[field];
    }
    existing.estimatedCostUsd = existing.estimatedCostUsd == null || row.estimatedCostUsd == null
      ? null : existing.estimatedCostUsd + row.estimatedCostUsd;
  }
  return [...result.values()];
}

// Each host runs its usual query. Merge only filtered reports, never the
// lifetime session badges or raw logs. A host failure must stay visible.
export function combinedUsageSource(hosts: Host[]): SessionUsageSource {
  async function collect(query: CodexSessionUsageQuery, scan?: SyncOptions) {
    const { fromTimestamp, toTimestamp, usagePlans, excludeUsagePlans, instanceId, projectKey } = query;
    const scope = { fromTimestamp, toTimestamp, usagePlans, excludeUsagePlans, includeProjects: true };
    const results = await Promise.allSettled(hosts.map(async host => {
      // Check the instance before sending its ID or starting a scan.
      const before = instanceId ? await host.querySessionUsage(scope) : undefined;
      if (before && !before.instances.some(item => item.id === instanceId)) {
        return { options: before };
      }
      // A scan can add projects. Discover them before disclosing a selected path.
      const sync = scan && await host.syncSessionUsage(projectKey === undefined ? scan : { ...scan, query: scope });
      if (projectKey !== undefined) {
        const options = (scan ? sync?.report : before) ?? await host.querySessionUsage(scope);
        if (!options.projectOptions.some(item => item.id === projectKey)) return { options, sync };
        return { options, sync, report: await host.querySessionUsage(query) };
      }
      const report = sync?.report ?? await host.querySessionUsage(query);
      return { options: before ?? report, sync, report };
    }));
    const available: HostOptions[] = [];
    const reports: Report[] = [];
    const byHost: Row[] = [];
    const missingHosts: string[] = [];
    const sync: SyncResult = { imported: 0, skipped: 0, filesScanned: 0, filesChanged: 0,
      deferredFiles: 0, errors: [], rebuilt: true };
    results.forEach((result, i) => {
      const { id, name } = hosts[i];
      if (result.status === 'rejected') {
        missingHosts.push(name);
        sync.errors.push(name + ' · ' + String(result.reason));
        sync.rebuilt = false;
        return;
      }
      const { options, report, sync: scanned } = result.value;
      available.push(options);
      if (report) {
        reports.push(report);
        byHost.push({ key: id, label: name, ...report.totals, estimatedCostUsd: getCompleteSessionUsageCost(report) ?? null });
      }
      if (scanned) {
        for (const field of ['imported', 'skipped', 'filesScanned', 'filesChanged', 'deferredFiles'] as const) {
          sync[field] += scanned[field];
        }
        sync.rebuilt &&= scanned.rebuilt;
        sync.errors.push(...scanned.errors.map(error => name + ' · ' + error));
      }
    });
    if (!reports.length && missingHosts.length) throw new Error(sync.errors.join('\n'));
    if (!reports.length) sync.rebuilt = false;
    const sum = (key: 'eventCount' | 'filesTracked' | 'lastErrorCount' | 'deferredFiles') =>
      reports.reduce((n, r) => n + r[key], 0);
    const options = (key: 'modelOptions' | 'projectOptions' | 'instances') =>
      [...new Map(available.flatMap(r => r[key].map(item => [item.id, item] as const))).values()];
    const rows = (key: 'byDay' | 'byHour' | 'byModel' | 'byProject' | 'byPlan') =>
      mergeUsageRows(reports.flatMap(r => r[key] ?? []));
    const total = mergeUsageRows(byHost.map(row => ({ ...row, key: '' })))[0] ?? {
      requestCount: 0, inputTokens: 0, cachedInputTokens: 0, outputTokens: 0, totalTokens: 0, estimatedCostUsd: 0,
    };
    const report: Report = {
      totals: { requestCount: total.requestCount, inputTokens: total.inputTokens, cachedInputTokens: total.cachedInputTokens,
        outputTokens: total.outputTokens, totalTokens: total.totalTokens, estimatedCostUsd: total.estimatedCostUsd ?? undefined },
      byHost, missingHosts, byPlan: rows('byPlan'), byModel: rows('byModel'), byProject: rows('byProject'),
      byDay: rows('byDay').sort((a, b) => a.key.localeCompare(b.key)), byHour: rows('byHour'),
      byInstance: reports.flatMap(r => r.byInstance), instances: options('instances'),
      projectOptions: options('projectOptions'), modelOptions: options('modelOptions'),
      projectsPending: available.some(r => r.projectsPending),
      fromTimestamp: reports[0]?.fromTimestamp ?? fromTimestamp, toTimestamp: reports[0]?.toTimestamp ?? toTimestamp,
      lastSyncedAt: reports.length && Math.min(...reports.map(r => r.lastSyncedAt ?? 0)) || null,
      filesTracked: sum('filesTracked'), eventCount: sum('eventCount'),
      deferredFiles: sum('deferredFiles'), lastErrorCount: sum('lastErrorCount'),
    };
    return { ...sync, report };
  }
  return {
    querySessionUsage: async query => (await collect(query)).report,
    syncSessionUsage: options => collect(options.query ?? {}, options),
  };
}
