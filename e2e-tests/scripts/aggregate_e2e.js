// Runs in the isolated SDK mongod container.
const assert = require("node:assert/strict");
const d = db.getSiblingDB("rust_sdk_e2e");

function command(spec) {
    const result = d.runCommand(spec);
    assert.equal(result.ok, 1, EJSON.stringify(result));
    return result;
}

d.t.drop();
d.empty.drop();
command({create: "empty"});
const rows = [{_id: 1, v: "a"}, {_id: 2, v: "b"}, {_id: 3, v: "c"}];
assert.equal(d.t.insertMany(rows).acknowledged, true);
const sorted = {$sort: {_id: 1}};
const map = {$rustSdkE2e: {}};
const pass = {$sdkPass: {}};
const typed = {$sdkTyped: {add: 4}};
const windowStage = {$sdkReverse: {limit: 2}};
const source = n => ({$sdkPerfSource: {rows: n, payload_bytes: 2}});
const generated = n => Array.from({length: n}, (_, i) => ({_id: Long.fromNumber(i), payload: "xx"}));
const configured = {rustSdkE2eExtensionParam: "sdk_manifest_probe"};
const mapped = rows.map(r => ({...r, ...configured}));
const added = rows.map(r => ({...r, sum: r._id + 4}));

function equal(actual, expected, label) {
    // Normalize mongosh realm objects while preserving BSON numeric types.
    const canonical = value => JSON.parse(EJSON.stringify(value, {relaxed: false}));
    assert.deepEqual(canonical(actual), canonical(expected), label);
}
function results(label, collection, stages, expected) {
    equal(collection.aggregate(stages).toArray(), expected, label);
}
function rejects(stage, reason) {
    let error;
    try { d.t.aggregate([stage]).toArray(); } catch (e) { error = e; }
    assert.ok(error && String(error).includes(reason), "unexpected failure for " + EJSON.stringify(stage) + ": " + error);
}
function contains(obj, key, value) {
    if (!obj || typeof obj !== "object") return false;
    return Object.keys(obj).some(k => (k === key && (value === undefined || Number(obj[k]) === value)) ||
        contains(obj[k], key, value));
}

results("manifest options", d.t, [sorted, map], mapped);
results("nested arguments", d.t, [sorted, {$rustSdkE2e: {probe: [null, {x: true}]}}], mapped.map(r => ({...r, probe: [null, {x: true}]})));
results("downstream match", d.t, [sorted, map, {$match: {_id: 2}}], [mapped[1]]);
results("synthetic row only once", d.empty, [map], [configured]);
results("passthrough", d.t, [sorted, pass], rows);
results("empty passthrough", d.empty, [pass], []);
results("typed mapping", d.t, [sorted, typed], added);
results("typed upstream empty", d.empty, [typed], []);
results("bounded reverse", d.t, [sorted, windowStage], [rows[1], rows[0]]);
results("window larger than input", d.t, [sorted, {$sdkReverse: {limit: 6}}], [...rows].reverse());
results("empty window", d.empty, [windowStage], []);
results("chained transforms", d.t, [sorted, typed, pass, windowStage], [added[1], added[0]]);
results("generator ignores collection", d.t, [source(3)], generated(3));
results("metadata survives passthrough", d.t, [
    {$sdkPerfSource: {rows: 2, payload_bytes: 2, metadata: true}},
    pass,
    {$set: {score: {$meta: "vectorSearchScore"}}}
], generated(2).map(row => ({...row, score: 0.5})));
results("source EOF", d.empty, [source(0)], []);
results("source and downstream limit", d.empty, [source(5), {$limit: 2}], generated(2));
results("source and window", d.empty, [source(4), windowStage], generated(2).reverse());
rejects({$sdkTyped: {add: "bad"}}, "add must be an integer");
rejects({$sdkReverse: {limit: 0}}, "positive limit");
rejects({$sdkPerfSource: {rows: 2, fail_at: 1}}, "performance fixture failure");
results("server recovers after stage errors", d.t, [sorted, pass], rows);

// Explicit commands expose firstBatch, nextBatch and cursor IDs.
function openCursor() {
    return command({aggregate: "t", pipeline: [source(3)], cursor: {batchSize: 1}}).cursor;
}
let cursor = openCursor();
equal(cursor.firstBatch, generated(1), "first batch");
const rest = [];
for (let i = 0; i < 3 && !cursor.id.isZero(); ++i) {
    cursor = command({getMore: cursor.id, collection: "t", batchSize: 1}).cursor;
    rest.push(...cursor.nextBatch);
}
equal(rest, generated(3).slice(1), "getMore preserves source position");
assert.ok(cursor.id.isZero(), "cursor must reach EOF");
const early = openCursor();
assert.ok(!early.id.isZero());
const killed = command({killCursors: "t", cursors: [early.id]});
equal(killed.cursorsKilled, [early.id], "early close");
const plan = d.t.explain("queryPlanner").aggregate([typed]);
assert.ok(contains(plan.stages, "$sdkTyped"), "missing typed stage in explain");
const stats = d.t.explain("executionStats").aggregate([source(3)]);
assert.ok(contains(stats.stages, "$sdkPerfSource") && contains(stats.stages, "nReturned", 3), "unexpected source stats");
const typedStats = d.t.explain("executionStats").aggregate([typed]);
assert.ok(contains(typedStats.stages, "mapped", 3), "typed metrics missing from executionStats");
print("E2E_OK");
