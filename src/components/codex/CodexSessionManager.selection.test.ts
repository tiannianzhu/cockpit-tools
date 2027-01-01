import assert from 'node:assert/strict';
import test from 'node:test';
import { readFileSync } from 'node:fs';
import postcss from 'postcss';
import { createInstance } from 'i18next';
import en from '../../locales/en.json';
import { loadHookModule, settlePromises } from '../../../tests/helpers/reactHookHarness';
import * as sessionFilters from '../../utils/codexSessionFilters';
import * as sessionPresentation from '../../utils/codexSessionPresentation';

function nodes(tree: any): any[] {
  if (Array.isArray(tree)) return tree.flatMap(nodes);
  return tree && typeof tree === 'object' ? [tree, ...nodes(tree.props?.children)] : [];
}
function text(tree: any): string {
  if (Array.isArray(tree)) return tree.map(text).join('');
  return tree && typeof tree === 'object' ? text(tree.props?.children) : String(tree ?? '');
}
const prefix = 'codex.sessionManager.actions.';
async function harness(
  children: { sessionId: string; parentThreadId: string; sessionKind: string }[] = [],
  remote?: {
    invoke: (command: string, payload: any) => Promise<unknown>;
    aggregate?: boolean;
    list?: () => unknown;
    confirm?: () => boolean;
  },
) {
  const sessions = Array.from({ length: 18 }, (_, index) => ({
    sessionId: `chat-${index}`, cwd: index < 10 ? '/project-a' : '/project-b',
    title: `Chat ${index}`, updatedAt: 1, locations: [], sessionKind: 'conversation',
  }));
  const records = [...sessions, ...children.map(child => ({ ...sessions[0], ...child, title: child.sessionId }))];
  const store = { instances: [], listSessionsAcrossInstances: async () => records,
    getSessionTokenStatsAcrossInstances: async () => [] };
  const sshStore = { servers: remote?.aggregate ? [{ id: 'host', name: 'East' }] : [], error: null, fetchServers: async () => [] };
  const sessionListModule: Record<string, any> = {};
  const toolbarModule: Record<string, any> = {};
  const hookModule: Record<string, any> = {};
  const remoteService = {};
  const i18n = createInstance();
  await i18n.init({ lng: 'en', resources: { en: { translation: en } } });
  const t = (key: string, fallback: string, options?: Record<string, unknown>) =>
    key.startsWith(prefix) ? key : i18n.t(key, fallback, options);
  const confirmations: string[] = [];
  const error = { message: null, scrollKey: 0, set() {} };
  const h = loadHookModule(new URL('./CodexSessionManager.tsx', import.meta.url), {
    'react-i18next': { useTranslation: () => ({ t, i18n: { resolvedLanguage: 'en', language: 'en' } }) },
    '@tauri-apps/plugin-dialog': { confirm: async (message: string) => {
      confirmations.push(message);
      return remote?.confirm?.() ?? Boolean(remote);
    } },
    '@tauri-apps/api/core': { invoke: async (command: string, payload: any) => command === 'list_remote_codex_sessions'
      ? remote?.list?.() ?? { sessions: records.map(row => ({ ...row, id: row.sessionId, archived: false })) }
      : remote?.invoke(command, payload) },
    '../../utils/codexSessionUsageHosts': { combinedUsageSource: (sources: unknown[]) => sources },
    '../../services/remoteCodexSessionService': remoteService,
    './CodexSessionPreview': { SessionPreviewHost: { Provider: 'preview-host' } },
    './CodexSessionUsageBadge': { CodexSessionUsageBadge: 'usage-badge' },
    '@tauri-apps/api/event': { listen: async () => () => {} },
    '../../hooks/useDialogControls': { useDialogControls: () => ({}) },
    '../../hooks/useDurableUiSetting': { useDurableUiSetting: () => null },
    '../../stores/useCodexInstanceStore': { useCodexInstanceStore: (selector: any) => selector(store) },
    '../../services/codexInstanceService': {},
    '../../hooks/useCodexSessionList': hookModule,
    '../../utils/codexSessionFilters': sessionFilters,
    '../../utils/codexSessionPresentation': sessionPresentation,
    '../utils/codexSessionFilters': sessionFilters,
    '../utils/codexSessionPresentation': sessionPresentation,
    '../ModalErrorMessage': { ModalErrorMessage: 'error', useModalErrorState: () => error },
    '../quick-actions/QuickActions': { QuickActions: 'quick-actions' },
    '../workspace/features/SessionNavigator': { SessionNavigator: 'session-navigator' },
    '../SingleSelectDropdown': { SingleSelectDropdown: 'dropdown' },
    '../../stores/useSshServerStore': { useSshServerStore: (selector: any) => selector(sshStore) },
    './CodexSessionList': sessionListModule,
    './CodexSessionSearch': { CodexSessionSearch: 'search' },
    './CodexSessionToolbar': toolbarModule,
    './CodexSshSyncModal': { CodexSshSyncModal: 'ssh-sync-modal' },
    './RemoteCodexSessionManager': { RemoteCodexSessionManager: 'remote-session-manager' },
    './CodexSessionRowActions': { CodexSessionRowActions: 'row-actions' },
    './CodexSessionTrashModal': { CodexSessionTrashModal: 'trash-modal' },
    './CodexSessionExportModal': { CodexSessionExportModal: 'export-modal' },
    './CodexSessionImportModal': { CodexSessionImportModal: 'import-modal' },
    './CodexSessionTransfer': { CodexSessionTransfer: 'transfer', useCodexSessionTransfer: () => ({
      begin: () => 'transfer', getCurrentId: () => null, succeed() {}, fail() {},
    }) },
    './CodexSessionVisibilityRepairModal': { CodexSessionVisibilityRepairModal: 'repair-dialog' },
    './CodexSessionUsagePanel': { CodexSessionUsagePanel: 'usage-panel', CodexSessionUsageSummary: 'usage-summary', useInitialSessionUsageCheck: () => ({}) },
  }, { localStorage: { getItem: () => null }, window: { setTimeout, clearTimeout }, console });
  Object.assign(sessionListModule, h.loadModule(new URL('./CodexSessionList.tsx', import.meta.url)));
  Object.assign(toolbarModule, h.loadModule(new URL('./CodexSessionToolbar.tsx', import.meta.url)));
  Object.assign(hookModule, h.loadModule(new URL('../../hooks/useCodexSessionList.ts', import.meta.url)));
  const renderComponents = (tree: any): any => {
    if (Array.isArray(tree)) return tree.map(renderComponents);
    if (typeof tree?.type === 'function' && ['CodexSessionToolbar', 'CodexSessionList', 'SessionBranch'].includes(tree.type.name)) {
      return renderComponents(tree.type(tree.props));
    }
    if (tree && typeof tree === 'object' && tree.props?.children !== undefined) {
      return { ...tree, props: { ...tree.props, children: renderComponents(tree.props.children) } };
    }
    return tree;
  };
  if (remote) {
    Object.assign(remoteService, h.loadModule(new URL('../../services/remoteCodexSessionService.ts', import.meta.url)));
    if (remote.aggregate) {
      h.render(() => h.exports.CodexSessionManager({ host: 'all', onHostChange() {} }));
    } else {
      const manager = h.loadModule(new URL('./RemoteCodexSessionManager.tsx', import.meta.url));
      h.render(() => renderComponents(manager.RemoteCodexSessionManager({ serverId: 'host', serverName: 'Host' })));
    }
  } else h.render(() => {
    const app = h.exports.CodexSessionManager({ host: 'local', onHostChange() {} });
    const findLocal = (tree: any): any => {
      if (Array.isArray(tree)) return tree.map(findLocal).find(Boolean);
      if (!tree || typeof tree !== 'object') return null;
      if (tree.type?.name === 'LocalCodexSessionManager') return tree;
      return findLocal(tree.props?.children);
    };
    const local = findLocal(app);
    assert.ok(local, 'local host view must render');
    return renderComponents(local.type(local.props));
  });
  await settlePromises(); h.flush(); await settlePromises();
  const rendered = () => nodes(h.flush());
  const button = (key: string) => {
    const matches = rendered().filter((node) => node.type === 'button' && (node.props['aria-label'] ?? text(node)).includes(prefix + key));
    assert.equal(matches.length, 1, `${key} must have exactly one button`);
    return matches[0];
  };
  const groups = () => rendered().filter((node) => node.props?.className === 'codex-session-folder__checkbox');
  const rows = () => rendered().filter((node) => node.props?.className === 'codex-session-row__checkbox');
  const assertCount = (count: number) => {
    for (const action of ['copyToInstance', 'exportSessions', 'moveToTrash']) {
      const node = button(action);
      assert.equal(node.props.disabled, count === 0);
      const counters = nodes(node).filter((item) => item.props?.className === 'codex-session-manager__action-count');
      assert.equal(counters.length, 1);
      assert.equal(text(counters[0]), `(${count})`);
      assert.equal(counters[0].props.style.minWidth, '4ch', 'count width must not depend on selection');
    }
  };
  return { h, rendered, button, groups, rows, assertCount, confirmations };
}

test('remote trash sends one batch of roots and reports partial results or transport errors after refresh', async () => {
  const calls: any[] = [];
  const app = await harness([{ sessionId: 'side', parentThreadId: 'chat-0', sessionKind: 'attached' }], {
    invoke: async (command, payload) => {
      calls.push({ command, ...payload });
      if (calls.length > 1) throw new Error('connection lost');
      return { trashedSessionCount: 10, failures: ['chat-1: rejected'] };
    },
  });
  try {
    app.groups()[0].props.onChange();
    app.button('moveToTrash').props.onClick();
    await settlePromises();
    assert.equal(calls.length, 1);
    assert.equal(calls[0].command, 'trash_remote_codex_sessions');
    assert.equal(calls[0].serverId, 'host');
    assert.ok(!calls[0].resumeOnly);
    assert.deepEqual([...calls[0].sessionIds].sort(), Array.from({ length: 10 }, (_, i) => 'chat-' + i));
    const alert = () => text(app.rendered().find(node => node.props?.role === 'alert'));
    assert.match(alert(), /Moved 10.*\nchat-1: rejected/);
    assert.equal(app.button('moveToTrash').props.disabled, true);
    app.groups()[1].props.onChange();
    app.button('moveToTrash').props.onClick();
    await settlePromises();
    assert.equal(calls.length, 2);
    assert.match(alert(), /connection lost/);
  } finally { app.h.unmount(); }
});

test('remote pending cleanup is discoverable with no ordinary conversations and confirms one group at a time', async () => {
  const first = { id: 'missing-1', title: 'Interrupted chat', sessionCount: 5 };
  const second = { id: 'missing-2', title: 'Second interrupted chat', sessionCount: 2 };
  let pendingTrash = [first, second];
  let accepted = false;
  const calls: unknown[] = [];
  const app = await harness([], {
    list: () => ({ sessions: [], pendingTrash, total: 0 }),
    confirm: () => accepted,
    invoke: async (command, payload) => {
      calls.push({ command, ...payload, sessionIds: [...payload.sessionIds] });
      pendingTrash = [second];
      return { trashedSessionCount: 5, failures: [] };
    },
  });
  try {
    const actions = () => app.rendered().filter(node => node.type === 'button' && /^Continue cleanup/.test(text(node)));
    assert.equal(actions().length, 2);
    assert.match(text(app.h.flush()), /Interrupted chat.*5 total in this group, including sessions already removed/);
    assert.equal(app.rows().length, 0);
    actions()[0].props.onClick();
    assert.ok(actions().every(action => action.props.disabled));
    await settlePromises();
    assert.equal(calls.length, 0);
    assert.equal(actions().length, 2);
    assert.match(app.confirmations[0], /Interrupted chat.*5 total.*already removed/s);
    assert.match(app.confirmations[0], /Only the remaining.*backup.*Trash/s);

    accepted = true;
    actions()[0].props.onClick();
    await settlePromises();
    assert.deepEqual(calls, [{ command: 'trash_remote_codex_sessions', serverId: 'host', sessionIds: [first.id], resumeOnly: true }]);
    assert.equal(actions().length, 1);
    assert.doesNotMatch(text(app.h.flush()), /5 total in this group/);
    assert.match(text(app.h.flush()), /Second interrupted chat/);
    assert.match(text(app.rendered().find(node => node.props?.role === 'status')), /Moved 5/);
  } finally { app.h.unmount(); }
});

test('remote pending cleanup failure refreshes the group and leaves it available for retry', async () => {
  const group = { id: 'missing', title: 'Interrupted chat', sessionCount: 3 };
  let refreshes = 0;
  const app = await harness([], {
    list: () => {
      refreshes++;
      return { sessions: [], pendingTrash: [group], total: 0 };
    },
    invoke: async () => { throw new Error('connection lost'); },
  });
  try {
    const action = () => app.rendered().find(node => node.type === 'button' && /^Continue cleanup/.test(text(node)));
    assert.ok(action());
    action().props.onClick();
    await settlePromises();
    assert.equal(refreshes, 2);
    assert.match(text(app.rendered().find(node => node.props?.role === 'alert')), /connection lost/);
    assert.equal(action().props.disabled, false);
  } finally { app.h.unmount(); }
});

test('trash confirmation counts only selected descendants, including nested side chats', async () => {
  const app = await harness([
    { sessionId: 'side', parentThreadId: 'chat-0', sessionKind: 'attached' },
    { sessionId: 'agent', parentThreadId: 'chat-0', sessionKind: 'subagent' },
    { sessionId: 'nested', parentThreadId: 'agent', sessionKind: 'attached' },
    { sessionId: 'other', parentThreadId: 'chat-11', sessionKind: 'attached' },
  ]);
  try {
    app.groups()[0].props.onChange();
    app.assertCount(10);
    app.button('moveToTrash').props.onClick();
    await settlePromises();
    assert.equal(app.confirmations.length, 1);
    assert.match(app.confirmations[0], /Side chats \(2\)/);
    assert.match(app.confirmations[0], /Subagents \(1\)/);
    app.assertCount(10);
    app.rendered().find(node => node.props?.className === 'codex-session-folder__expand').props.onClick();
    const toggle = app.rendered().find(node => node.props?.className === 'codex-session-branch__toggle');
    assert.match(text(toggle), /Side chats \(1\)/);
    assert.match(text(toggle), /Subagents \(1\)/);
    toggle.props.onClick();
    assert.equal(app.rows().length, 10);
    assert.match(text(app.h.flush()), /Side chat ·/);
    assert.match(text(app.h.flush()), /Subagent ·/);
  } finally { app.h.unmount(); }
});

test('rapid batched group toggles use the latest selection and preserve other groups', async () => {
  const app = await harness();
  try {
    app.assertCount(0);
    const toggle = app.groups()[0].props.onChange;
    toggle(); toggle();
    app.assertCount(0);
    app.groups()[1].props.onChange();
    app.assertCount(8);
    const again = app.groups()[0].props.onChange;
    for (let index = 0; index < 20; index++) again();
    app.assertCount(8);
    assert.equal(app.groups()[0].props.checked, false);
    assert.equal(app.groups()[1].props.checked, true);
    again(); app.assertCount(18);
    again(); app.assertCount(8);
  } finally { app.h.unmount(); }
});

test('single, group and select-all changes keep exactly one batch action and correct counts', async () => {
  const app = await harness();
  try {
    app.assertCount(0);
    for (let index = 0; index < 20; index++) {
      app.button('selectAllSessions').props.onClick(); app.assertCount(18);
      app.button('clearSelectedSessions').props.onClick(); app.assertCount(0);
      if (!app.rows().length) {
        app.rendered().find((node) => node.props?.className === 'codex-session-folder__expand').props.onClick();
      }
      app.rows()[0].props.onChange(); app.assertCount(1);
      app.rows()[0].props.onChange(); app.assertCount(0);
    }
  } finally { app.h.unmount(); }
});

test('direct index repair and visibility entries route to one dialog with the selected chats', async () => {
  const app = await harness();
  try {
    app.groups()[1].props.onChange();
    app.button('repairIndex').props.onClick();
    let dialogs = app.rendered().filter((node) => node.type === 'repair-dialog');
    assert.equal(dialogs.length, 1);
    assert.equal(dialogs[0].props.open, true);
    assert.equal(dialogs[0].props.repairKind, 'history');
    assert.equal(dialogs[0].props.selectedSessionIds.length, 8);
    dialogs[0].props.onClose();
    assert.equal(app.rendered().find((node) => node.type === 'repair-dialog').props.open, false);
    app.button('repairVisibility').props.onClick();
    dialogs = app.rendered().filter((node) => node.type === 'repair-dialog');
    assert.equal(dialogs.length, 1);
    assert.equal(dialogs[0].props.repairKind, 'visibility');
  } finally { app.h.unmount(); }
});

test('selection toolbar overrides inherited fading transitions and reserves numeric width', () => {
  const css = postcss.parse(readFileSync(new URL('../../styles/pages/codex-session-manager.css', import.meta.url), 'utf8'));
  const values = (selector: string) => {
    const found: Record<string, string> = {};
    css.walkRules(selector, (rule) => { rule.walkDecls((decl) => { found[decl.prop] = decl.value; }); });
    return found;
  };
  const scope = '.codex-session-manager:not(.codebuddy-session-manager) .is-selection .codex-session-manager__action-button';
  assert.equal(values(scope).transition, 'none');
  assert.equal(values(`${scope}:disabled`).opacity, '1');
  assert.equal(values(`${scope}:disabled`).color, 'var(--text-muted)');
  assert.equal(values('.codex-session-manager__action-count')['font-variant-numeric'], 'tabular-nums');
  assert.equal(values('.codex-session-manager__action-count')['flex-shrink'], '0');
});

test('all hosts offers only usage and sends account and time filters to the registered remote', async () => {
  const calls: any[] = [];
  const app = await harness([], {
    aggregate: true,
    invoke: async (command, args) => calls.push([command, args.serverId, args.query]),
  });
  try {
    const panel = app.rendered().find(node => node.type === 'usage-panel');
    assert.ok(panel.props.aggregate);
    assert.deepEqual(Array.from(panel.props.source, (s: any) => s.id), ['local', 'host']);
    assert.equal(app.rows().length, 0);
    assert.equal(calls.length, 0);
    const query = { fromTimestamp: 60, toTimestamp: 119, usagePlans: ['pro'] };
    await panel.props.source[1].querySessionUsage(query);
    assert.deepEqual(calls, [['query_remote_codex_session_usage', 'host', query]]);
  } finally {
    app.h.unmount();
  }
});
