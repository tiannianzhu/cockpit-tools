import assert from 'node:assert/strict';
import test from 'node:test';
import { buildGroups, buildSessionTrees, flattenSessionTrees, formatTokenStats, resolveGroupLabel } from './codexSessionPresentation';
import { filterCodexSessionsByArchive, filterCodexSessionsByKind } from './codexSessionFilters';
import type { CodexSessionRecord } from '../types/codex';

test('session token labels use the report units and preserve total-only and empty states', () => {
  const stats = { sessionId: 's', inputTokens: 1_250_000, outputTokens: 12_000, totalTokens: 1_262_000 };
  assert.equal(formatTokenStats(stats, 'zh-CN'), '125.0 万 / 1.2 万 tokens');
  assert.equal(formatTokenStats(stats, 'en'), '1.25M / 12.0K tokens');
  const empty = { sessionId: 's', inputTokens: 0, outputTokens: 0, totalTokens: 0 };
  assert.equal(formatTokenStats({ ...empty, totalTokens: 25_000 }, 'zh-TW'), '2.5 萬 tokens');
  assert.equal(formatTokenStats({ ...empty, outputTokens: 15 }, 'en'), '0 / 15 tokens');
  assert.equal(formatTokenStats(empty, 'en'), '');
  assert.equal(formatTokenStats(undefined, 'en'), '');
});

const record = (sessionId: string, cwd: string, updatedAt: number, sessionKind = 'conversation', archived = false): CodexSessionRecord => ({
  sessionId, cwd, updatedAt, sessionKind, archived, title: sessionId, locationCount: 1, locations: [],
});
test('shared list groups and sorts filtered sessions without mutating input', () => {
  const rows = [
    { ...record('older', '/work/a', 1), projectName: 'Research' },
    record('review', '/work/a', 5, 'subagent'),
    record('archived', '/work/a', 6, 'conversation', true),
    record('newer', '/work/b', 3),
    { ...record('same-project', '/work/a', 2), projectName: 'Other project name' },
  ];
  const original = structuredClone(rows);
  const groups = buildGroups(filterCodexSessionsByArchive(filterCodexSessionsByKind(rows, 'conversation'), 'active'));
  assert.deepEqual(groups.map(g => [g.cwd, g.sessions.map(s => s.sessionId)]), [
    ['/work/b', ['newer']], ['/work/a', ['same-project', 'older']],
  ]);
  assert.equal(groups[1].projectName, 'Research');
  assert.deepEqual(rows, original);
});
test('project label prefers saved project name, otherwise uses directory basename', () => {
  assert.equal(resolveGroupLabel('/work/project', 'Research'), 'Research');
  assert.equal(resolveGroupLabel('/work/project'), 'project');
});

test('agents follow explicit parent IDs across projects and archive states', () => {
  const root = record('root', '/main', 1);
  const child = { ...record('child', '/other', 2, 'subagent', true), parentThreadId: 'root' };
  const grandchild = { ...record('grandchild', '/other', 3, 'subagent'), parentThreadId: 'child' };
  const orphan = { ...record('orphan', '/main', 4, 'subagent'), parentThreadId: 'missing' };
  const review = record('review', '/main', 5, 'subagent');
  const rows = [grandchild, child, root, orphan, review];
  const original = structuredClone(rows);
  const trees = buildSessionTrees(rows);
  assert.deepEqual(trees.map(row => row.sessionId), ['root']);
  assert.equal(trees[0].children?.[0].sessionId, 'child');
  assert.equal(trees[0].children?.[0].children?.[0].sessionId, 'grandchild');
  const active = filterCodexSessionsByArchive(trees, 'active');
  assert.equal(active[0].children?.[0].archived, true);
  assert.deepEqual(buildGroups(active)[0].sessions.map(row => row.sessionId), ['root']);
  assert.deepEqual(flattenSessionTrees(trees).map(row => row.sessionId), ['root', 'child', 'grandchild']);
  assert.deepEqual(rows, original);
});

test('unattached agents and cyclic relationships are not independently manageable', () => {
  const rows = [
    { ...record('a', '/', 1, 'subagent'), parentThreadId: 'b' },
    { ...record('b', '/', 1, 'subagent'), parentThreadId: 'a' },
    record('Approval review', '/', 1),
    record('external', '/', 1, 'external'),
  ];
  assert.deepEqual(buildSessionTrees(rows).map(row => row.sessionId), ['Approval review', 'external']);
});

test('side chats stay with their parent across filters and never become standalone roots', () => {
  const trees = buildSessionTrees([
    record('root', '/main', 1),
    { ...record('side', '/other', 2, 'attached', true), parentThreadId: 'root' },
    { ...record('agent', '/other', 3, 'subagent'), parentThreadId: 'side' },
    record('detached', '/main', 4, 'attached'),
    { ...record('missing', '/main', 5, 'attached'), parentThreadId: 'unknown' },
    record('fork', '/main', 6),
    record('archived', '/main', 7, 'conversation', true),
    { ...record('active-side', '/other', 8, 'attached'), parentThreadId: 'archived' },
  ]);
  const visible = filterCodexSessionsByArchive(trees, 'active');
  assert.deepEqual(visible.map(row => row.sessionId), ['root', 'fork']);
  assert.deepEqual(flattenSessionTrees([visible[0]]).map(row => row.sessionId), ['root', 'side', 'agent']);
  const archived = filterCodexSessionsByArchive(trees, 'archived');
  assert.deepEqual(flattenSessionTrees(archived).map(row => row.sessionId), ['archived', 'active-side']);
});
