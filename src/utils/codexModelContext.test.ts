import assert from 'node:assert/strict';
import test from 'node:test';
import { loadHookModule } from '../../tests/helpers/reactHookHarness';

test('model templates derive a missing compact limit from the default window only', () => {
  const windows = { context_window: 1001, max_context_window: 2000 };
  const models = [
    { ...windows, slug: 'automatic', auto_compact_token_limit: null },
    { ...windows, slug: 'explicit', auto_compact_token_limit: 800 },
    { ...windows, slug: 'invalid', auto_compact_token_limit: 0 },
  ];
  const { getCodexModelContextTemplate } = loadHookModule(new URL('./codexModelContext.ts', import.meta.url), {
    '../../resources/codex/codex_client_models.json': { default: { models } },
  }).exports;

  assert.equal(getCodexModelContextTemplate('automatic').auto_compact_token_limit, 900);
  assert.equal(getCodexModelContextTemplate('explicit').auto_compact_token_limit, 800);
  assert.throws(() => getCodexModelContextTemplate('invalid'), /Invalid context fields/);
});
