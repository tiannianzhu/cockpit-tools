import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import test from 'node:test';
import vm from 'node:vm';
import ts from 'typescript';
import { settlePromises } from '../../../tests/helpers/reactHookHarness';
import { resolveAccountUsageBaseUrl } from '../../utils/openaiOfficialUsage';
import { resolveCodexApiProviderPresetId, CODEX_API_PROVIDER_CUSTOM_ID } from '../../utils/codexProviderPresets';
import { isCodexApiKeyAccount } from '../../types/codex';
import type { CodexAccount } from '../../types/codex';
import {
  compareCodexModelProviderChatTestRecords,
  findCodexModelProviderForAccount,
  type CodexModelProviderChatTestRecord,
} from '../../services/codexModelProviderService';
import {
  resolveCodexModelProviderAccountName,
  shouldSyncCodexModelProviderAccountName,
} from '../../utils/codexModelProviderAccountName';

function source(file: string) {
  return ts.createSourceFile(file, readFileSync(new URL(file, import.meta.url), 'utf8'), ts.ScriptTarget.Latest, true);
}

const controller = source('./CodexModelProviderManager.tsx');
const view = source('./CodexModelProviderEditor.tsx');

function find(file: ts.SourceFile, match: (node: ts.Node) => boolean) {
  const visit = (node: ts.Node): ts.Node | undefined => match(node) ? node : ts.forEachChild(node, visit);
  const node = visit(file);
  assert.ok(node, `Missing provider editor expression in ${file.fileName}`);
  return node;
}

// Execute the actual callbacks and JSX with isolated IPC and synthetic accounts.
function compile(expression: string) {
  return new vm.Script(ts.transpileModule(`(${expression})`, {
    compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX },
  }).outputText);
}

function handler(name: string, state: object) {
  const node = find(controller, (n) => ts.isVariableDeclaration(n) && n.name.getText() === name);
  assert.ok(ts.isVariableDeclaration(node) && node.initializer, name);
  return compile(node.initializer.getText()).runInNewContext(Object.assign(state, { useCallback: (fn: unknown) => fn }));
}

const renderRow = find(view, (node) => ts.isArrowFunction(node) &&
  node.getText().includes('codex-provider-key-row is-editing'));
const saveButton = find(view, (node) => ts.isJsxElement(node) &&
  node.openingElement.tagName.getText() === 'button' && node.openingElement.getText().includes('codex-provider-save-button'));
const render = compile(`{ row: ${renderRow.getText()}, save: () => (${saveButton.getText()}) }`);

function elements(value: any): any[] {
  if (Array.isArray(value)) return value.flatMap(elements);
  return value?.props ? [value, ...elements(value.props.children)] : [];
}

function harness() {
  const key = { id: 'key', name: 'Original', apiKey: 'sk-fixture' };
  const provider = { id: 'provider', name: 'Relay', baseUrl: 'https://relay.example/v1', apiKeys: [key] };
  const writes: unknown[][] = [];
  const renamedAccounts: unknown[][] = [];
  const state: Record<string, any> = {
    exports: {},
    require: createRequire(import.meta.url),
    // Desktop WebViews may not implement browser prompts. The editor must work without one.
    window: { prompt() { throw new Error('Browser prompts are unavailable'); } },
    currentEditingProvider: provider, providers: [provider], saving: false, editingApiKey: null,
    issue: undefined, fieldHint: () => null,
    apiKeyVisible: false, apiKeyCopied: false, copyError: { clear() {} },
    accounts: [
      { id: 'linked', account_name: key.name, api_provider_id: provider.id, openai_api_key: key.apiKey },
      { id: 'custom', account_name: 'My custom name', api_provider_id: provider.id, openai_api_key: key.apiKey },
      { id: 'other', account_name: key.name, api_provider_id: provider.id, openai_api_key: 'sk-other-fixture' },
    ],
    t: (name: string, fallback?: any) => typeof fallback === 'string' ? fallback
      : fallback ? fallback.defaultValue.replace('{{error}}', fallback.error) : name,
    setFormError(value: unknown) { state.formError = value; },
    setNotice(value: unknown) { state.notice = value; },
    setSaving(value: boolean) { state.saving = value; },
    setEditingApiKey(value: any) {
      state.editingApiKey = typeof value === 'function' ? value(state.editingApiKey) : value;
    },
    renameApiKeyOnCodexModelProvider: async (...args: unknown[]) => { writes.push(args); },
    updateCodexAccountName: async (...args: unknown[]) => { renamedAccounts.push(args); },
    emitAccountsChanged: async () => {}, reloadProviders: async () => {},
    normalizeCodexModelProviderBaseUrl: (value: string) => value.replace(/\/$/, ''),
    resolveCodexModelProviderAccountName, shouldSyncCodexModelProviderAccountName, findCodexModelProviderForAccount,
    isCodexApiKeyAccount: () => true, parseServiceError: (error: unknown) => String(error),
    maskApiKey: () => 'sk-****', Check: 'check', X: 'close', KeyRound: 'key-icon',
    Pencil: 'pencil', Trash2: 'trash', Eye: 'eye', EyeOff: 'eye-off', Copy: 'copy',
  };
  state.handleRenameApiKey = handler('handleRenameApiKey', state);
  const editor = render.runInNewContext(state);
  const row = () => elements(editor.row(key));
  const rename = () => state.handleRenameApiKey(provider, key);
  const submit = () => { row()[0].props.onSubmit({ preventDefault() {} }); return settlePromises(); };
  const button = (title: string) => row().find((node) => node.type === 'button' && node.props.title === title)!;
  return { state, writes, renamedAccounts, key, row, button, rename, submit, save: editor.save };
}

test('rename opens an inline name editor without a browser prompt and saves only the name', async () => {
  const h = harness();
  h.button('重命名').props.onClick();
  assert.equal('apiKey' in h.state.editingApiKey, false);
  assert.equal('originalApiKey' in h.state.editingApiKey, false);
  const inputs = h.row().filter((node) => node.type === 'input');
  assert.equal(inputs.length, 1);
  assert.equal(inputs[0].props.type, 'text');
  assert.equal(inputs[0].props.value, 'Original');
  assert.equal(inputs[0].props.autoFocus, true);
  assert.equal(h.writes.length, 0);
  inputs[0].props.onChange({ target: { value: '  新名称 🔑  ' } });
  await h.submit();
  assert.deepEqual(h.writes, [['provider', 'key', '新名称 🔑']]);
  assert.deepEqual(h.renamedAccounts, [['linked', '新名称 🔑']]);
  assert.equal(h.key.apiKey, 'sk-fixture');
  assert.equal(h.state.editingApiKey, null);
  assert.equal(h.state.saving, false);
});

test('saving the provider cannot discard an open key draft', () => {
  const h = harness();
  assert.equal(h.save().props.disabled, false);
  for (const title of ['重命名', 'codex.modelProviders.editApiKey']) {
    h.button(title).props.onClick();
    assert.equal(h.save().props.disabled, true);
    h.button('Cancel').props.onClick();
    assert.equal(h.save().props.disabled, false);
  }
});

test('a saved rename refreshes after all linked updates finish even if one fails', async () => {
  const h = harness();
  const events: string[] = [];
  h.state.accounts.push({ ...h.state.accounts[0], id: 'failed' });
  h.state.updateCodexAccountName = async (id: string) => {
    if (id === 'failed') throw new Error('sync failed');
    await settlePromises();
    events.push(id);
  };
  h.state.emitAccountsChanged = async () => { events.push('changed'); };
  h.state.reloadProviders = async (merge = true) => { events.push(merge ? 'merge' : 'reload'); };
  h.button('重命名').props.onClick();
  h.row().find((node) => node.type === 'input').props.onChange({ target: { value: 'New' } });
  await h.rename();
  assert.deepEqual(h.writes, [['provider', 'key', 'New']]);
  assert.deepEqual(events, ['linked', 'changed', 'reload']);
  assert.equal(h.state.editingApiKey, null);
  assert.equal(h.state.saving, false);
  assert.match(h.state.formError.message, /已重命名.*账号.*重命名失败.*sync failed/s);
  assert.equal(h.state.notice, null);
});

test('credential editing uses its own save path and exposes the key field', async () => {
  const h = harness();
  let saves = 0;
  h.state.handleSaveApiKeyEdit = async () => { saves += 1; };
  h.button('codex.modelProviders.editApiKey').props.onClick();
  assert.equal(h.state.editingApiKey.mode, 'credentials');
  assert.deepEqual(h.row().filter((node) => node.type === 'input').map((node) => node.props.type), ['text', 'password']);
  await h.submit();
  assert.equal(saves, 1);
  assert.equal(h.writes.length, 0);
});

test('cancel and Escape discard the draft while a busy rename cannot submit again', async () => {
  const h = harness();
  h.button('重命名').props.onClick();
  h.button('Cancel').props.onClick();
  assert.equal(h.state.editingApiKey, null);
  h.button('重命名').props.onClick();
  let stopped = false;
  h.row()[0].props.onKeyDown({ key: 'Escape', nativeEvent: { isComposing: true } });
  assert.equal(h.row()[0].type, 'form');
  h.row()[0].props.onKeyDown({ key: 'Escape', nativeEvent: {}, preventDefault() {}, stopPropagation() { stopped = true; } });
  assert.equal(stopped, true);
  assert.equal(h.state.editingApiKey, null);
  h.button('重命名').props.onClick();
  h.state.saving = true;
  assert.equal(h.button('Save').props.disabled, true);
  await h.rename();
  assert.equal(h.writes.length, 0);
});

test('a failed rename retains the editable draft and reports the error inside the provider modal', async () => {
  const h = harness();
  h.button('重命名').props.onClick();
  h.row().find((node) => node.type === 'input').props.onChange({ target: { value: 'Retry this name' } });
  h.state.renameApiKeyOnCodexModelProvider = async () => { throw new Error('write failed'); };
  await h.rename();
  assert.equal(h.state.editingApiKey.name, 'Retry this name');
  assert.match(h.state.formError.message, /write failed/);
  assert.equal(h.state.saving, false);
  assert.equal(h.state.notice, null);
  assert.equal(h.renamedAccounts.length, 0);
});

test('switching a managed CLI to a gateway starts continuation through that gateway only', async () => {
  const calls: string[][] = [];
  const run = handler('executeProviderLaunchPreview', {
    providerLaunchPreview: {
      instanceId: 'cli-instance', instanceName: 'CLI',
      account: { id: 'custom-key' }, provider: { id: 'relay', baseUrl: 'https://fixture.invalid' },
    },
    setNotice() {},
    isCodexApiKeyAccount: () => true,
    updateAccountInstanceAccess() {},
    resolveCodexApiProviderPresetId: () => 'custom',
    resolveGatewayModeByWireApi: () => 'gateway',
    resolveProviderWireApi: () => 'responses',
    buildCodexProviderGatewayBindId: (id: string) => `gateway:${id}`,
    resolveCodexProviderBindAccountId: (_account: unknown, id: string) => id,
    displayInstances: [{ id: 'cli-instance', launchMode: 'cli' }],
    async startCodexInstance(id: string, options: { pendingSwitch: { bindAccountId: string, launchMode: string } }) {
      calls.push(['start', id, options.pendingSwitch.bindAccountId, options.pendingSwitch.launchMode]);
    },
    async executeCodexInstanceLaunchCommand(id: string, _a: unknown, _b: unknown, options: { afterSwitch: boolean }) {
      calls.push(['launch', id, String(options.afterSwitch)]);
    },
    async switchInstanceAccount(id: string, binding: string) {
      calls.push(['switch', id, binding]);
      return false;
    },
    async reloadCurrentAccount() {},
    async reloadLocalAccessState() {},
    async reloadCodexInstances() {},
    setLastEnabledProviderId() {},
    setProviderLaunchPreview() {},
    parseServiceError: String,
    t: (key: string) => key,
  });
  assert.equal(await run(true), true);
  assert.equal(await run(false), true);
  assert.deepEqual(calls, [
    ['start', 'cli-instance', 'gateway:custom-key', 'cli'],
    ['launch', 'cli-instance', 'true'],
    ['switch', 'cli-instance', 'gateway:custom-key'],
  ]);
});

test('provider test order prefers successful providers with shorter total duration', () => {
  const fixture = {
    providerName: 'Fixture', wireApi: 'responses', accessMode: 'gateway',
    prompt: 'ping', timestamp: 0,
  } as const;
  const records: CodexModelProviderChatTestRecord[] = [
    { ...fixture, providerId: 'failed-first', success: false, durationMs: 1 },
    { ...fixture, providerId: 'slow', success: true, firstTextMs: 5, durationMs: 100 },
    { ...fixture, providerId: 'unknown', success: true },
    { ...fixture, providerId: 'fast', success: true, firstTextMs: 10, durationMs: 30 },
    { ...fixture, providerId: 'failed-second', success: false },
  ];
  assert.deepEqual(records.sort(compareCodexModelProviderChatTestRecords).map((item) => item.providerId),
    ['fast', 'slow', 'unknown', 'failed-first', 'failed-second']);
});

test('testing from a provider card selects only that provider', () => {
  const first = { id: 'first' };
  const second = { id: 'second' };
  let selected: string[] = [];
  const set = () => {};
  const open = handler('openBatchTestModal', {
    filteredProviders: [first, second],
    selectedProviderIds: new Set([second.id]),
    getSelectedProviderApiKey: () => ({ id: 'key' }),
    batchTestSession: null,
    setBatchTestSelectedProviderIds: (ids: Set<string>) => { selected = [...ids]; },
    setBatchTestResultSelectedProviderIds: set, setBatchTestSearchQuery: set, setBatchTestFilter: set,
    setBatchTestModelId: set, setBatchTestModelCustom: set, setBatchTestError: set,
    setBatchTestCancelling: set, setBatchTestSession: set, setBatchTestStep: set, setBatchTestModalOpen: set,
  });
  open(first);
  assert.deepEqual(selected, [first.id]);
  open();
  assert.deepEqual(selected, [second.id]);
});

test('opening a provider’s instance configuration forwards the chosen ID and surfaces opener errors', async () => {
  const opened: string[] = [];
  const notices: Array<{ tone: string; text: string } | null> = [];
  const context = {
    setNotice(value: (typeof notices)[number]) { notices.push(value); },
    async openCodexInstanceConfigToml(id: string) {
      opened.push(id);
      if (id === 'missing') throw new Error('config missing');
    },
    parseServiceError: (error: Error) => error.message,
    t: (key: string, args: { error: string }) => `${key} ${args.error}`,
  };
  const run = handler('handleOpenInstanceConfig', context);
  await run('missing');
  assert.equal(notices[notices.length - 1]?.tone, 'error');
  assert.equal(notices[notices.length - 1]?.text, 'instances.form.codexQuickConfig.openFailed config missing');
  await run('separate-profile');
  assert.deepEqual(opened, ['missing', 'separate-profile']);
  assert.equal(notices[notices.length - 1], null);
});

test('provider dragging persists only the final order, even if mouse-up is handled twice', () => {
  const saved: string[][] = [];
  const context = {
    providerCustomSortProviderIds: ['p1', 'p2', 'p3'],
    draggedProviderCustomSortId: 'p1',
    dragOrderRef: { current: null },
    saveProviderOrder: (order: string[]) => saved.push([...order]),
    setDraggedProviderCustomSortId() {},
    setProviderCustomSortDropTargetId() {},
    setDragOrder(order: string[] | null) {
      if (order) context.providerCustomSortProviderIds = order;
    },
  };
  const move = handler('handleProviderCustomSortDragMove', context);
  const stop = handler('stopProviderCustomSortDragging', context);
  move('p2');
  move('p3');
  assert.equal(saved.length, 0);
  stop();
  stop();
  assert.deepEqual(saved, [['p2', 'p3', 'p1']]);
});

test('editing only a provider key retains each linked account mode and its model settings', async () => {
  const provider = {
    id: 'provider', name: 'Official endpoint', baseUrl: 'https://api.openai.com/v1',
    modelCatalog: ['provider-default'], wireApi: 'responses', supportsWebsockets: true,
    apiKeys: [{ id: 'key', apiKey: 'new-key', name: 'Key' }],
  };
  const account = {
    email: 'api@example.com', tokens: { access_token: '', id_token: '' }, created_at: 1, last_used: 1,
    id: 'old-id', auth_mode: 'apikey', openai_api_key: 'old-key', api_base_url: provider.baseUrl,
    api_provider_mode: 'custom', api_provider_id: provider.id, api_model_catalog: ['account-model'], api_wire_api: 'responses',
    api_sync_model_catalog_to_codex: true, api_supports_vision: true,
    api_model_vision_support: { 'account-model': true }, api_vision_routing_model: 'account-model',
    api_model_context_windows: { 'account-model': 256000 }, api_supports_websockets: false,
    account_name: 'Original',
  } as CodexAccount;
  const updates: unknown[][] = [];
  const context: Record<string, any> = {
    saving: false, providers: [provider], accounts: [account],
    editingApiKey: { mode: 'credentials', name: 'Key', providerId: 'provider', apiKeyId: 'key', apiKey: 'new-key', originalApiKey: 'old-key' },
    isCodexApiKeyAccount, resolveCodexApiProviderPresetId, CODEX_API_PROVIDER_CUSTOM_ID, resolveAccountUsageBaseUrl,
    findCodexModelProviderForAccount,
    normalizeCodexModelProviderBaseUrl: (url: string) => url.replace(/\/+$/, '').toLowerCase(),
    resolveProviderWireApi: () => 'responses',
    updateApiKeyOnCodexModelProvider: async () => provider,
    updateCodexApiKeyCredentials: async (...args: unknown[]) => { updates.push(args); },
    reloadProviders: async () => {}, emitAccountsChanged: async () => {},
    setSaving() {}, setNotice() {}, setFormError() {}, setEditingApiKey() {}, t: (key: string) => key,
  };
  const save = handler('handleSaveApiKeyEdit', context);
  await save();
  assert.equal(updates.length, 1);
  assert.equal(updates[0][1], 'new-key');
  assert.equal(updates[0][3], 'custom', 'official URL must not rewrite an existing custom mode');
  assert.deepEqual(updates[0][6], ['account-model']);
  assert.deepEqual(updates[0][8], { 'account-model': true });
  assert.equal(updates[0][9], 'account-model');
  assert.equal(updates[0][11], false);
  assert.equal(updates[0][12], true);
  assert.equal(updates[0][13], 'Original');
  assert.deepEqual(updates[0][14], { 'account-model': 256000 });
  account.api_provider_mode = 'openai_builtin';
  await save();
  assert.equal(updates[1][3], 'openai_builtin');
  account.api_base_url = undefined;
  await save();
  assert.equal(updates[2][3], 'openai_builtin', 'implicit official URL still links to the provider key');
});
