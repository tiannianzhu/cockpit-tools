import type { TFunction } from 'i18next';
import type { CodexSessionRecord, CodexSessionTokenStats, CodexSessionTrashSummary } from '../types/codex';
import { buildSessionGroups, resolveGroupLabel as resolveDirectoryLabel, type SessionGroup as DirectorySessionGroup } from './sessionHelpers';

export type SessionTree = CodexSessionRecord & { children?: SessionTree[] };

export type SessionGroup = DirectorySessionGroup<SessionTree> & {
  /** 官方客户端项目名（可重命名），优先用作分组标题。 */
  projectName?: string | null;
};

export function buildGroups(sessions: SessionTree[]): SessionGroup[] {
  const projectNames = new Map<string, string>();
  for (const { cwd, projectName } of sessions) {
    if (projectName?.trim() && !projectNames.has(cwd)) projectNames.set(cwd, projectName);
  }
  return buildSessionGroups(sessions).map(group => ({
    ...group,
    projectName: projectNames.get(group.cwd) ?? null,
  }));
}

export function formatRelativeTime(value: number | null | undefined, isZh: boolean): string {
  if (!value) return isZh ? '时间未知' : 'Unknown';
  const diffSeconds = Math.max(0, Math.floor(Date.now() / 1000) - value);
  const minute = 60;
  const hour = 60 * minute;
  const day = 24 * hour;
  const week = 7 * day;

  if (diffSeconds < hour) {
    const minutes = Math.max(1, Math.floor(diffSeconds / minute));
    return isZh ? `${minutes} 分钟` : `${minutes}m`;
  }
  if (diffSeconds < day) {
    const hours = Math.floor(diffSeconds / hour);
    return isZh ? `${hours} 小时` : `${hours}h`;
  }
  if (diffSeconds < week) {
    const days = Math.floor(diffSeconds / day);
    return isZh ? `${days} 天` : `${days}d`;
  }
  const weeks = Math.floor(diffSeconds / week);
  return isZh ? `${weeks} 周` : `${weeks}w`;
}

export function resolveGroupLabel(cwd: string, projectName?: string | null): string {
  return projectName?.trim() || resolveDirectoryLabel(cwd);
}

export function formatBytes(value: number): string {
  if (value >= 1024 ** 3) return `${(value / 1024 ** 3).toFixed(1)} GB`;
  if (value >= 1024 ** 2) return `${(value / 1024 ** 2).toFixed(1)} MB`;
  if (value >= 1024) return `${(value / 1024).toFixed(1)} KB`;
  return `${value} B`;
}

export function formatLargeNumber(value: number): string {
  if (value >= 1_000_000) {
    return `${(value / 1_000_000).toFixed(1)}M`;
  }
  if (value >= 1_000) {
    return `${(value / 1_000).toFixed(1)}K`;
  }
  return value.toLocaleString();
}


export function formatTokenStats(stats?: CodexSessionTokenStats): string {
  if (!stats) {
    return '';
  }
  const input = stats.inputTokens ?? 0;
  const output = stats.outputTokens ?? 0;
  const total = stats.totalTokens ?? 0;
  // #1510: when only total is available, show total-only instead of 0/0.
  if (input === 0 && output === 0) {
    if (total > 0) {
      return `${formatLargeNumber(total)} tokens`;
    }
    return '';
  }
  return `${formatLargeNumber(input)} / ${formatLargeNumber(output)} tokens`;
}


export function isChildSession(kind?: string): boolean {
  return kind === 'subagent' || kind === 'attached';
}

export function formatChildKind(t: TFunction, kind?: string): string {
  return kind === 'attached' ? t('codex.sessionManager.kind.attached', '侧边对话')
    : t('codex.sessionManager.kind.subagent', '子代理');
}

type SessionRelation = Pick<CodexSessionRecord, 'sessionKind' | 'parentThreadId'>;

/** Also handles older trash entries where only the parent ID identifies a subagent. */
export function formatChildCounts(t: TFunction, rows: SessionRelation[]): string {
  let attached = 0;
  let agents = 0;
  for (const row of rows) {
    if (row.sessionKind === 'attached') attached++;
    else if (row.sessionKind === 'subagent' || row.parentThreadId) agents++;
  }
  return [
    attached && t('codex.sessionManager.sideChats', '侧边对话（{{count}}）', { count: attached }),
    agents && t('codex.sessionManager.childAgents', '子代理（{{count}}）', { count: agents }),
  ].filter(Boolean).join(' · ');
}

export function withChildCounts(t: TFunction, message: string, rows: SessionRelation[]): string {
  const counts = formatChildCounts(t, rows);
  return counts ? message + '\n' + t('codex.sessionManager.confirm.includes', '一并处理 {{counts}}', { counts }) : message;
}

export function buildTrashSummaryText(
  t: TFunction,
  summary: Pick<CodexSessionTrashSummary, 'trashedSessionCount' | 'failures'>,
): string {
  if (summary.failures?.length) {
    return t('codex.sessionManager.messages.trashPartial', '已将 {{count}} 条会话（含侧边对话和子代理）移入废纸篓。以下项目未完成或需要检查：', { count: summary.trashedSessionCount }) + '\n' + summary.failures.join('\n');
  }
  if (summary.trashedSessionCount === 0) {
    return t('codex.sessionManager.messages.trashSummaryEmpty', '所选会话在当前实例集合中不存在，无需处理');
  }
  return t('codex.sessionManager.messages.trashSummary',
    '已将 {{count}} 条会话移到废纸篓，并已在官方 Codex 中删除',
    { count: summary.trashedSessionCount });
}

export function moveToTrashConfirmation(t: TFunction, selected: SessionTree[]): string {
  const message = t('codex.sessionManager.confirm.message',
    '确定将所选的 {{count}} 条主会话移到废纸篓吗？之后可以恢复。', { count: selected.length });
  return withChildCounts(t, message, flattenSessionTrees(selected));
}

/** Only explicit parent IDs define hierarchy. Orphaned children never become main chats. */
export function buildSessionTrees(sessions: CodexSessionRecord[]): SessionTree[] {
  const nodes = new Map(sessions.map(session => [session.sessionId, { ...session, children: [] as SessionTree[] }]));
  const roots: SessionTree[] = [];
  for (const node of nodes.values()) {
    if (node.parentThreadId) {
      nodes.get(node.parentThreadId)?.children.push(node);
    } else if (!isChildSession(node.sessionKind)) {
      roots.push(node);
    }
  }
  return roots;
}

export function flattenSessionTrees(sessions: SessionTree[]): SessionTree[] {
  return sessions.flatMap(session => [session, ...flattenSessionTrees(session.children ?? [])]);
}
