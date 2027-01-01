import assert from 'node:assert/strict';
import test from 'node:test';
import type { CodexSessionUsageQuery, CodexSessionUsageReport } from '../types/codex';
import { combinedUsageSource, mergeUsageRows } from './codexSessionUsageHosts';

function sample(id: string, cost: number | null = 0.25): CodexSessionUsageReport {
  const totals = { inputTokens: 20, cachedInputTokens: 15, outputTokens: 2, totalTokens: 22,
    requestCount: 1, estimatedCostUsd: cost ?? 0 };
  const row = { ...totals, key: 'gpt', label: 'gpt', estimatedCostUsd: cost };
  return {
    totals, byModel: [row], byPlan: [{ ...row, key: 'pro' }], byDay: [{ ...row, key: '2027-01-01' }],
    byInstance: [{ ...row, key: id }], instances: [{ id, name: id }], byProject: [],
    projectsPending: false, modelOptions: [{ id: 'gpt', name: 'gpt' }], projectOptions: [],
    lastSyncedAt: 20, filesTracked: 2, eventCount: 10, deferredFiles: 0, lastErrorCount: 0,
  };
}

test('three hosts share filters and sum costs and cached tokens without merging instances', async () => {
  const scope = { usagePlans: ['pro'], fromTimestamp: 100, toTimestamp: 200 };
  const source = combinedUsageSource(['local', 'east', 'west'].map(id => ({
    id, name: id,
    async querySessionUsage(query) { assert.deepEqual(query, scope); return sample(id); },
    async syncSessionUsage(options) {
      assert.deepEqual(options, { rebuild: true, query: scope });
      return { imported: 1, skipped: 0, filesScanned: 2, filesChanged: 1, errors: [],
        deferredFiles: 0, rebuilt: true, report: sample(id) };
    },
  })));
  const report = await source.querySessionUsage(scope);
  assert.equal(report.totals.totalTokens, 66);
  assert.equal(report.totals.estimatedCostUsd, 0.75);
  assert.equal(report.byPlan?.[0].cachedInputTokens, 45);
  assert.equal(report.byDay[0].requestCount, 3);
  assert.equal(report.modelOptions.length, 1);
  assert.equal(report.byInstance.length, 3);
  assert.deepEqual(report.byHost?.map(r => r.label), ['local', 'east', 'west']);
  const sync = await source.syncSessionUsage({ rebuild: true, query: scope });
  assert.equal(sync.report?.totals.totalTokens, 66);
  assert.equal(sync.filesScanned, 6);
});

test('partial host results identify omissions, all failures reject and mixed prices stay unknown', async () => {
  const failed = { id: 'west', name: 'West', async querySessionUsage() { throw Error('offline'); },
    async syncSessionUsage() { throw Error('offline'); } };
  const source = combinedUsageSource([failed, { ...failed, id: 'east', name: 'East',
    async querySessionUsage() { return sample('east'); } }]);
  const report = await source.querySessionUsage({});
  assert.deepEqual(report.missingHosts, ['West']);
  assert.equal(report.totals.requestCount, 1);
  await assert.rejects(source.syncSessionUsage({}), /West/);
  const rows = mergeUsageRows([...sample('east').byModel, ...sample('west', null).byModel]);
  assert.equal(rows[0].estimatedCostUsd, null);
  assert.equal(rows[0].totalTokens, 44);
});

test('project paths and instance IDs only reach their owners on query, refresh and rebuild', async () => {
  const calls: [string, string, CodexSessionUsageQuery | undefined][] = [];
  const path = '/Users/me/private';
  const source = combinedUsageSource(['local', 'east', 'west'].map(id => {
    const projects = id === 'local' ? [path, ''] : ['/shared'];
    const report = { ...sample(id, id === 'west' ? null : 0.25),
      projectOptions: projects.map(key => ({ id: key, name: key })) };
    return {
      id, name: id,
      async querySessionUsage(query) { calls.push([id, 'read', query]); return report; },
      async syncSessionUsage({ query, rebuild }) {
        calls.push([id, rebuild ? 'rebuild' : 'refresh', query]);
        return { imported: 1, skipped: 0, filesScanned: 2, filesChanged: 1, errors: [],
          deferredFiles: 0, rebuilt: !!rebuild, report };
      },
    };
  }));
  const all = await source.querySessionUsage({ includeProjects: true });
  calls.length = 0;
  const local = { includeProjects: true, projectKey: path };
  const report = await source.querySessionUsage(local);
  const instance = { includeProjects: true, instanceId: 'local' };
  await source.syncSessionUsage({ query: instance });
  const rebuilt = await source.syncSessionUsage({ query: local, rebuild: true });
  assert.deepEqual(calls.filter(([, , q]) => q?.instanceId || q?.projectKey !== undefined),
    [['local', 'read', local], ['local', 'refresh', instance], ['local', 'read', local]]);
  assert.deepEqual(calls.filter(([, action]) => action === 'refresh').map(([id]) => id), ['local']);
  assert.deepEqual(report.byHost?.map(row => row.key), ['local']);
  assert.deepEqual(report.missingHosts, []);
  assert.deepEqual(report.instances, all.instances);
  assert.deepEqual(report.projectOptions, all.projectOptions);
  assert.equal(rebuilt.filesScanned, 6);
  assert.deepEqual(rebuilt.report?.byHost?.map(row => row.key), ['local']);
  const shared = await source.querySessionUsage({ includeProjects: true, projectKey: '/shared' });
  assert.deepEqual(shared.byHost?.map(row => row.key), ['east', 'west']);
  assert.equal(shared.totals.estimatedCostUsd, undefined);
  assert.equal(shared.byHost?.[1].estimatedCostUsd, null);
  const unknown = await source.querySessionUsage({ includeProjects: true, projectKey: '' });
  assert.deepEqual(unknown.byHost?.map(row => row.key), ['local']);
  calls.length = 0;
  const conflict = await source.querySessionUsage({ ...local, instanceId: 'east' });
  assert.ok(calls.every(([, , q]) => q?.instanceId == null && q?.projectKey === undefined));
  assert.equal(conflict.totals.requestCount, 0);
  assert.deepEqual(conflict.byHost, []);
});

test('a refresh can discover another host has added the selected project in the same period', async () => {
  const query = { projectKey: '/shared', fromTimestamp: 1, toTimestamp: 5, includeProjects: true };
  const source = combinedUsageSource(['local', 'east'].map(id => {
    let present = id === 'local';
    return {
      id, name: id,
      async querySessionUsage() {
        return { ...sample(id), projectOptions: present ? [{ id: '/shared', name: 'shared' }] : [] };
      },
      async syncSessionUsage() {
        present = true;
        return { imported: 1, skipped: 0, filesScanned: 1, filesChanged: 1, errors: [],
          deferredFiles: 0, rebuilt: false };
      },
    };
  }));
  assert.deepEqual((await source.querySessionUsage(query)).byHost?.map(row => row.key), ['local']);
  const sync = await source.syncSessionUsage({ query });
  assert.deepEqual(sync.report?.byHost?.map(row => row.key), ['local', 'east']);
});

test('discover owners without private filters on a fresh source, retry failed hosts and respect changed ranges', async () => {
  const path = '/home/east/repo';
  let offline = true;
  const calls: [string, CodexSessionUsageQuery][] = [];
  const source = combinedUsageSource(['east', 'west'].map(id => ({
    id, name: id,
    async querySessionUsage(query) {
      calls.push([id, query]);
      if (id === 'west' && offline) throw Error('offline');
      const owns = query.includeProjects && (id === 'east' || query.fromTimestamp === 1);
      return { ...sample(id), projectOptions: owns ? [{ id: path, name: path }] : [] };
    },
    async syncSessionUsage() { throw Error('unexpected sync'); },
  })));
  const query = { includeProjects: true, projectKey: path, fromTimestamp: 2 };
  const first = await source.querySessionUsage({ ...query, instanceId: 'east' });
  assert.deepEqual(first.missingHosts, ['west']);
  offline = false;
  const next = await source.querySessionUsage(query);
  assert.deepEqual(next.missingHosts, []);
  assert.deepEqual(next.byHost?.map(row => row.key), ['east']);
  assert.ok(calls.every(([id, q]) => id === 'east' || (q.projectKey == null && q.instanceId == null)));
  const wider = await source.querySessionUsage({ ...query, fromTimestamp: 1 });
  assert.deepEqual(wider.byHost?.map(row => row.key), ['east', 'west']);
  await source.querySessionUsage({ fromTimestamp: 2 });
  assert.deepEqual((await source.querySessionUsage(query)).byHost?.map(row => row.key), ['east']);
});
