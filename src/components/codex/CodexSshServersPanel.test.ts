import assert from 'node:assert/strict';
import test from 'node:test';
import * as syncStatus from '../../utils/sshSyncStatus';
import type { SshServerDraft } from '../../types/sshServer';
import { loadHookModule, settlePromises } from '../../../tests/helpers/reactHookHarness';

function nodes(tree: any): any[] {
  if (Array.isArray(tree)) return tree.flatMap(nodes);
  if (!tree || typeof tree !== 'object' || !tree.props) return [];
  return [tree, ...nodes(tree.props.children)];
}

function fixture(file: string, exportName: string) {
  const state: any = {
    servers: ['a', 'b'].map(id => ({ id, name: id, host: 'fixture.invalid', username: 'fixture', port: 22,
      codex_home: '~/.codex', auth: { kind: 'agent' }, sync_on_codex_switch: true, last_sync: null })),
    selectedServerIds: ['a'], loading: false, error: null, lastSyncResult: null,
    async fetchServers() {},
    sshConfigHosts: [],
    async fetchSshConfigHosts() {
      state.sshConfigHosts = [{ alias: 'research-host', hostname: 'fixture.invalid', port: 2222, user: 'fixture' }];
    },
    async setServerSelected(id: string, selected: boolean) {
      state.selectedServerIds = !selected
        ? state.selectedServerIds.filter((item: string) => item !== id) : [...state.selectedServerIds, id];
    },
  };
  const t = (key: string, fallback: any, params: Record<string, unknown> = {}) =>
    (typeof fallback === 'string' ? fallback : fallback?.defaultValue ?? key)
      .replace(/{{(\w+)}}/g, (_match: string, name: string) => String(params[name] ?? fallback?.[name] ?? ''));
  const useSshServerStore = Object.assign((selector?: any) => selector ? selector(state) : state, { getState: () => state });
  const module = loadHookModule(new URL(file, import.meta.url), {
    'react-i18next': { useTranslation: () => ({ t }) },
    '@tauri-apps/api/event': { listen: async () => () => {} },
    '@tauri-apps/plugin-dialog': {},
    '../../stores/useSshServerStore': { useSshServerStore },
    '../../stores/useRemoteEnvironmentStore': { useRemoteEnvironmentStore: (select: any) => select(state) },
    '../../utils/sshSyncStatus': syncStatus,
    './CodexSshSyncModal': { CodexSshSyncModal: 'ssh-sync-modal' },
  });
  const component = module.exports[exportName];
  return { state, module, render: () => module.render(() => component({})) };
}

const followButton = (row: any) => nodes(row).find(node => node.type === 'button'
  && node.props.className === 'codex-ssh-panel__item-main');

test('host follow controls independently enable two targets and disable only the chosen target', async () => {
  const s = fixture('./CodexSshServersPanel.tsx', 'CodexSshServersPanel');
  try {
    let rows = nodes(s.render()).filter(node => node.type === 'article');
    assert.deepEqual(rows.map(row => followButton(row).props['aria-pressed']), [true, false]);
    assert.equal(followButton(rows[1]).props.disabled, false);
    followButton(rows[1]).props.onClick();
    await settlePromises();
    rows = nodes(s.module.flush()).filter(node => node.type === 'article');
    assert.deepEqual(rows.map(row => followButton(row).props['aria-pressed']), [true, true]);
    assert.deepEqual(s.state.selectedServerIds, ['a', 'b']);
    followButton(rows[0]).props.onClick();
    await settlePromises();
    rows = nodes(s.module.flush()).filter(node => node.type === 'article');
    assert.deepEqual(rows.map(row => followButton(row).props['aria-pressed']), [false, true]);
    assert.deepEqual(s.state.selectedServerIds, ['b']);
  } finally { s.module.unmount(); }
});

test('settings count all automatic targets and open the host controls while preserving selection', () => {
  const s = fixture('./CodexSshSyncSettingsControl.tsx', 'CodexSshSyncSettingsControl');
  s.state.selectedServerIds = ['a', 'b'];
  try {
    const tree = s.render();
    assert.equal(nodes(tree).find(node => node.props.className === 'row-desc').props.children,
      '已启用 · 2 台服务器');
    const button = nodes(tree).find(node => node.type === 'button');
    button.props.onClick();
    assert.equal(nodes(s.module.flush()).find(node => node.type === 'ssh-sync-modal').props.open, true);
    assert.deepEqual(s.state.selectedServerIds, ['a', 'b']);
  } finally { s.module.unmount(); }
});

for (const [reason, key] of Object.entries({
  account_mismatch: 'accountUnconfirmed',
  account_unavailable: 'accountUnconfirmed',
  ssh_daemon_environment_unavailable: 'daemonEnvironmentUnavailable',
  ssh_daemon_stop_failed: 'daemonStopFailed',
  ssh_daemon_account_read_failed: 'daemonAccountReadFailed',
  ssh_daemon_account_timeout: 'daemonAccountTimeout',
  ssh_daemon_precheck_read_failed: 'daemonPrecheckReadFailed',
  ssh_daemon_precheck_timeout: 'daemonPrecheckTimeout',
  ssh_daemon_reconnect_failed: 'daemonReconnectFailed',
})) {
  test(`a verified upload with ${reason} shows the failure on the host and in the summary`, () => {
    const s = fixture('./CodexSshServersPanel.tsx', 'CodexSshServersPanel');
    const result = {
      server_id: 'a', verified: true, bundle_hash: 'verified-upload',
      error: `ssh_connection_refresh_failed: ${reason}`,
    };
    s.state.servers[0].last_sync = result;
    s.state.lastSyncResult = result;
    try {
      const tree = nodes(s.render());
      for (const part of ['sync-status', 'footer']) {
        const status = tree.find(node => node.props.className === `codex-ssh-panel__${part} is-fail`);
        assert.equal(status?.props.children, `codex.ssh.${key}`);
      }
      assert.ok(!tree.some(node => node.props.children === 'codex.ssh.interruptRestart'));
    } finally { s.module.unmount(); }
  });
}

test('a busy host offers an interrupt only for its verified upload', async () => {
  const s = fixture('./CodexSshServersPanel.tsx', 'CodexSshServersPanel');
  const calls: string[][] = [];
  s.state.syncNow = async (...args: string[]) => {
    calls.push(args);
    return s.state.servers[0].last_sync;
  };
  s.state.applySyncResult = () => {};
  s.state.servers[0].last_sync = {
    verified: true, bundle_hash: 'verified-upload',
    error: 'ssh_connection_refresh_failed: ssh_daemon_busy',
  };
  try {
    const rows = nodes(s.render());
    const actions = rows.filter(node => node.props.children === 'codex.ssh.interruptRestart');
    assert.equal(actions.length, 1);
    assert.equal(actions[0].props.disabled, false);
    assert.equal(rows.find(node => node.props.className === 'codex-ssh-panel__sync-status is-pending')?.props.children,
      'codex.ssh.daemonBusy');
    actions[0].props.onClick();
    await settlePromises();
    assert.deepEqual(calls, [['a', 'verified-upload']]);
  } finally { s.module.unmount(); }
});

test('saving a new SSH alias uses the configured port when no override is entered', async () => {
  const s = fixture('./CodexSshServersPanel.tsx', 'CodexSshServersPanel');
  const saved: SshServerDraft[] = [];
  s.state.upsertServer = async (draft: SshServerDraft) => { saved.push(draft); };
  try {
    const form = () => nodes(s.module.flush()).find(node => node.type === 'form');
    const enter = (label: string, value: string) => {
      const field = nodes(form()).find(node => node.type === 'label'
        && node.props.children[0]?.props?.children === label);
      nodes(field).find(node => node.type === 'input').props.onChange({ target: { value } });
    };
    s.render();
    await settlePromises();
    const list = nodes(form()).find(node => node.type === 'datalist');
    assert.ok(list?.props.id);
    assert.equal(nodes(form()).find(node => node.props.placeholder === '192.168.1.10').props.list, list.props.id);
    assert.equal(nodes(list).find(node => node.type === 'option').props.value, 'research-host');
    enter('名称', 'Research host');
    enter('主机', 'research-host');
    form().props.onSubmit({ preventDefault() {} });
    await settlePromises();
    assert.equal(saved.length, 1);
    assert.equal(saved[0].host, 'research-host');
    assert.equal(saved[0].username, '');
    assert.equal(saved[0].port, 0);
  } finally { s.module.unmount(); }
});

test('SSH address and tooltip omit inherited settings and retain explicit overrides', () => {
  const s = fixture('./CodexSshServersPanel.tsx', 'CodexSshServersPanel');
  Object.assign(s.state.servers[0], { host: 'research-host', username: '', port: 0 });
  try {
    const rows = nodes(s.render()).filter(node => node.props.className === 'codex-ssh-panel__item-meta');
    assert.deepEqual(rows.map(row => row.props.title), [
      'research-host · ~/.codex', 'fixture@fixture.invalid:22 · ~/.codex',
    ]);
    const addresses = rows.map(row => nodes(row).find(node => node.type === 'code').props.children);
    assert.deepEqual(addresses.map(parts => [parts].flat().join('')), [
      'research-host', 'fixture@fixture.invalid:22',
    ]);
  } finally { s.module.unmount(); }
});

test('editing an SSH alias leaves its user and port under SSH config control', async () => {
  const s = fixture('./CodexSshServersPanel.tsx', 'CodexSshServersPanel');
  s.state.fetchSshConfigHosts = async () => { throw new Error('SSH config unavailable'); };
  Object.assign(s.state.servers[0], { username: '', port: 0 });
  let saved: any;
  s.state.upsertServer = async (draft: any) => { saved = draft; };
  try {
    nodes(s.render()).find(node => node.props['aria-label'] === '编辑').props.onClick();
    const form = nodes(s.module.flush()).find(node => node.type === 'form');
    const fields = nodes(form).filter(node => node.props.placeholder === 'SSH config');
    assert.equal(fields.length, 2);
    assert.ok(fields.every(field => !field.props.required && field.props.value === ''));
    form.props.onSubmit({ preventDefault() {} });
    await settlePromises();
    assert.equal(saved.username, '');
    assert.equal(saved.port, 0);
    assert.equal(saved.host, 'fixture.invalid');
  } finally { s.module.unmount(); }
});
