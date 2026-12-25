/**
 * 底栏模型下拉的确定性测试：不看界面，直接验过滤/分组的纯函数。
 * 用 node 跑：node web/test-model-groups.mjs
 */
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { transformSync } from 'esbuild';

const src = readFileSync(new URL('./src/modelGroups.ts', import.meta.url), 'utf8');
const { code } = transformSync(src, { loader: 'ts', format: 'esm', target: 'node20' });
const mod = await import('data:text/javascript;base64,' + Buffer.from(code).toString('base64'));
const { buildModelGroups, modelIsVisible, hostOf, isOpenRouterBase } = mod;

const OR = 'https://openrouter.ai/api/v1';
const CW = 'https://api.chatanywhere.tech/v1';
const V36 = 'https://free.v36.cm/v1';

// 1. 只有 OpenRouter 过滤付费模型；其它端点按用户配置原样显示
assert.equal(isOpenRouterBase(OR), true);
assert.equal(isOpenRouterBase(CW), false);
assert.equal(modelIsVisible(OR, 'nvidia/nemotron-3-ultra-550b-a55b:free'), true);
assert.equal(modelIsVisible(OR, 'minimax/minimax-m4'), false, 'OpenRouter 付费模型必须隐藏');
assert.equal(modelIsVisible(OR, 'baidu/ernie-5.5-flash-preview:free'), true);
assert.equal(modelIsVisible(CW, 'gpt-4.1-mini'), true, '其它端点不按 :free 过滤');
assert.equal(hostOf(OR), 'openrouter.ai');

// 2. 真实档位：付费 minimax 档位被剔除，free 档位保留，按 base_url 分三组
const profiles = [
  { id: 'p1', label: 'gpt-4.1-mini @ free.v36.cm', provider: 'custom', base_url: V36, model: 'gpt-4.1-mini' },
  { id: 'p2', label: 'deepseek-v4.1-flash @ api.chatanywhere.tech', provider: 'custom', base_url: CW, model: 'deepseek-v4.1-flash' },
  { id: 'p3', label: 'nemotron-3-ultra-550b · OpenRouter 免费', provider: 'custom', base_url: OR, model: 'nvidia/nemotron-3-ultra-550b-a55b:free' },
  { id: 'p4', label: 'minimax/minimax-m4 @ openrouter.ai', provider: 'custom', base_url: OR, model: 'minimax/minimax-m4' },
];
const endpointModels = [
  'minimax/minimax-m4',
  'google/gemma-4-31b-it:free',
  'nvidia/nemotron-3-ultra-550b-a55b:free', // 已存档，不应重复
  'openai/gpt-6.2-astra',
];
const groups = buildModelGroups(profiles, OR, endpointModels);
assert.deepEqual(groups.map((g) => g.label), ['free.v36.cm', 'api.chatanywhere.tech', 'openrouter.ai']);
const orGroup = groups.find((g) => g.key === OR);
assert.equal(orGroup.note, '免费');
assert.deepEqual(orGroup.options.map((o) => o.label), [
  'nvidia/nemotron-3-ultra-550b-a55b:free',
  'google/gemma-4-31b-it:free',
]);
assert.equal(orGroup.options.some((o) => o.label === 'minimax/minimax-m4'), false);
assert.equal(orGroup.options.filter((o) => o.label === 'nvidia/nemotron-3-ultra-550b-a55b:free').length, 1);

// 3. 非 OpenRouter 端点：端点模型正常进入对应组，不重复
const cwGroups = buildModelGroups(profiles, CW, ['gpt-4.1-mini', 'gpt-6.2-astra']);
const cwGroup = cwGroups.find((g) => g.key === CW);
// gpt-4.1-mini 的存档档位属于 free.v36.cm，与这里的 chatanywhere 是不同 API，
// 所以端点报出的同名模型仍要作为该组的新选项出现。
assert.deepEqual(cwGroup.options.map((o) => o.label), [
  'deepseek-v4.1-flash',
  'gpt-4.1-mini',
  'gpt-6.2-astra',
]);

// 4. 空数据不炸
assert.deepEqual(buildModelGroups([], null, []), []);

console.log('ALL PASS: 模型分组与 OpenRouter 付费模型过滤');
