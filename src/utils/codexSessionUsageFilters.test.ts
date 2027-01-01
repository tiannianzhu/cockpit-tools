import assert from 'node:assert/strict';
import test from 'node:test';
import type { CodexAccount } from '../types/codex';
import {
  accountPlanFilter, customUsagePeriod, usagePlanOwners, weeklyUsageReset, weeklyUsagePeriod,
} from './codexSessionUsageFilters';

const account = (id: string, plan_type: string) => ({
  id, plan_type, email: 'same@example.test',
  tokens: { access_token: 'fixture', id_token: 'id' },
} as CodexAccount);

test('account attribution follows unique request plans, not email, creator or active account', () => {
  const personal = account('personal', 'pro');
  const business = account('workspace', 'business');
  const owners = usagePlanOwners([personal, business]);
  assert.equal(owners.get('pro'), personal.id);
  assert.equal(owners.get('self_serve_business_prolite'), business.id);
  assert.equal(owners.has(''), false);
  assert.equal(owners.has('prolite'), false);
  assert.deepEqual(accountPlanFilter('', owners), {});
  assert.ok(accountPlanFilter(business.id, owners).usagePlans?.includes('self_serve_business_prolite'));
  const ambiguous = usagePlanOwners([personal, business, account('second', 'pro')]);
  assert.equal(ambiguous.has('pro'), false);
  assert.deepEqual(accountPlanFilter(personal.id, ambiguous).usagePlans, []);
  const unknown = accountPlanFilter('unknown', ambiguous);
  assert.equal(unknown.excludeUsagePlans, true);
  assert.equal(unknown.usagePlans?.includes('pro'), false);
  assert.equal(unknown.usagePlans?.includes('self_serve_business_prolite'), true);
});

test('specific business seats match their own tier and leave shared aliases ambiguous', () => {
  const lite = account('lite', 'self_serve_business_prolite');
  const pro = account('pro', 'self_serve_business_pro');
  const single = usagePlanOwners([lite]);
  assert.equal(single.has(pro.plan_type!), false);
  assert.equal(single.get('business'), lite.id);

  const owners = usagePlanOwners([lite, pro]);
  assert.deepEqual(accountPlanFilter(lite.id, owners).usagePlans, [lite.plan_type]);
  assert.deepEqual(accountPlanFilter(pro.id, owners).usagePlans, [pro.plan_type]);
  assert.equal(owners.has('business'), false);
  assert.equal(owners.has('team'), false);

  const team = account('group', 'team');
  assert.equal(usagePlanOwners([team]).get(lite.plan_type!), team.id);
  assert.equal(usagePlanOwners([team, lite]).has(lite.plan_type!), false);
});

test('weekly quota in either slot uses the actual reset second and non-overlapping weeks', () => {
  const reset = 1_800_000_017;
  const quota = { hourly_percentage: 60, weekly_percentage: 30, hourly_window_minutes: 300,
    weekly_window_minutes: 10080, weekly_reset_time: reset };
  assert.equal(weeklyUsageReset(quota), reset);
  assert.equal(weeklyUsageReset({ ...quota, weekly_window_present: false,
    hourly_window_present: true, hourly_window_minutes: 10080, hourly_reset_time: reset + 1 }), reset + 1);
  assert.equal(weeklyUsageReset({ ...quota, weekly_window_minutes: 300 }), undefined);
  assert.equal(weeklyUsageReset(undefined), undefined);
  assert.deepEqual(weeklyUsagePeriod(reset, 'currentWeek'), {
    fromTimestamp: 1_799_395_217, toTimestamp: 1_800_000_016,
  });
  assert.deepEqual(weeklyUsagePeriod(reset, 'previousWeek'), {
    fromTimestamp: 1_798_790_417, toTimestamp: 1_799_395_216,
  });
});

test('custom local times include the entire end minute and reject invalid or reversed input', () => {
  const from = '2027-01-01T09:12';
  const t = new Date(2027, 0, 1, 9, 12).getTime() / 1000;
  assert.deepEqual(customUsagePeriod(from, from), { fromTimestamp: t, toTimestamp: t + 59 });
  assert.equal(customUsagePeriod(from, '2027-01-01T09:11'), null);
  assert.equal(customUsagePeriod('', from), null);
  assert.equal(customUsagePeriod(from, '2027-02-30T09:12'), null);
});
