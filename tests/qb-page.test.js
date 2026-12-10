// 查询构建器页面逻辑自测（node 沙箱）
const fs = require('fs');
const html = fs.readFileSync('src/query.html', 'utf8');
const m = html.match(/<script>([\s\S]*?)<\/script>/);
const state = {
  conn: 0, index: "t", logic: "OR", size: 20,
  conds: [
    { f: "a", op: "term", v: "1" },
    { f: "b", op: "range", v: '{"gte":1}' },
    { f: "c", op: "exists", v: "" },
    { f: "d", op: "terms", v: "x, y" }
  ],
};
const js = m[1].replace('"__QB_STATE__"', JSON.stringify(state))
  + '\n;globalThis.__api = { buildBody, S, clause };';
global.openidea = { postMessage: () => {}, onMessage: () => {} };
global.document = {
  addEventListener: () => {},
  getElementById: () => ({ classList: { toggle: () => {}, add: () => {}, remove: () => {} }, querySelectorAll: () => [], innerHTML: '', appendChild: () => {}, value: '', textContent: '' }),
  createElement: () => ({ classList: { add: () => {}, toggle: () => {} }, style: {}, appendChild: () => {}, addEventListener: () => {}, setAttribute: () => {} }),
};
eval(js);

const assert = require('assert');
const { buildBody, S } = globalThis.__api;
// 模拟 DOMContentLoaded 里的状态还原（测试沙箱不触发事件）
Object.keys(state).forEach(k => { S[k] = state[k]; });
const b = buildBody();
assert.equal(b.query.bool.should.length, 4, "OR 组合应包含 4 条件");
assert.equal(b.query.bool.should[1] && JSON.stringify(b.query.bool.should[1]), '{"range":{"b":{"gte":1}}}', "range 组装");
assert.equal(JSON.stringify(b.query.bool.should[2]), '{"exists":{"field":"c"}}', "exists 组装");
assert.equal(JSON.stringify(b.query.bool.should[3]), '{"terms":{"d":["x","y"]}}', "terms 逗号拆分");
assert.equal(b.size, 20);
assert.equal(b.track_total_hits, true);

S.logic = 'AND';
const b2 = buildBody();
assert.deepEqual(b2.query, { bool: { must: [{ term: { a: 1 } }, { range: { b: { gte: 1 } } }, { exists: { field: "c" } }, { terms: { d: ["x", "y"] } }] } }, "AND 组合 + 数字识别");

// 空 conditions -> match_all
S.conds = [];
const b3 = buildBody();
assert.deepEqual(b3.query, { match_all: {} }, "无条件 match_all");

// 非法 range 抛可读错误
S.conds = [{ f: "n", op: "range", v: "abc" }];
assert.throws(() => buildBody(), /JSON 对象/, "range 非法值报错");

// size 钳制
S.conds = []; S.size = 999;
assert.equal(buildBody().size, 200, "size 上限 200");
S.size = 0;
assert.equal(buildBody().size, 1, "size 下限 1");

console.log('页面逻辑自测通过（9 项断言）');
