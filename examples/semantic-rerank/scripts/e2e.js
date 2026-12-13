const check = require("node:assert/strict");
const equal = (a, b) => check.deepEqual(JSON.parse(JSON.stringify(a)), JSON.parse(JSON.stringify(b)));
const c = db.getSiblingDB("rerank_test").articles;
c.drop();
const docs = [
  {_id: 1, title: "Facts", article: {body: "Carrots grow underground."}},
  {_id: 2, title: "Facts", article: {body: "Paris is the capital of France."}},
  {_id: 3, title: "Outside window"},
];
c.insertMany(docs);
const args = {
  query: {text: "What is the capital city of France?"},
  path: "article.body", numDocsToRerank: 2, scoreField: "score"
};
for (const path of ["article.body", ["title", "article.body"]]) {
  const result = c.aggregate([{$sort: {_id: 1}}, {$semanticRerank: {...args, path}}]).toArray();
  equal(result.map(d => d._id), [2, 1]);
  check.ok(result[0].score > result[1].score);
  for (const row of result) {
    delete row.score;
    equal(docs[row._id - 1], row);
  }
}
// The first two titles are identical. The third row has no matching text path.
const ties = c.aggregate([{$sort:{_id:-1}}, {$match:{_id:{$lt:3}}},
  {$semanticRerank:{...args,path:"title"}}]).toArray();
equal(ties.map(row => row._id), [2, 1]);
check.equal(ties[0].score, ties[1].score);
const projected = c.aggregate([
  {$sort: {_id: 1}}, {$project: {_id: 0, text: "$article.body"}},
  {$semanticRerank: {...args, path: "text"}}, {$limit: 1}
]).toArray();
equal(projected[0].text, docs[1].article.body);
equal(c.aggregate([{$match: {_id: 0}}, {$semanticRerank: args}]).toArray(), []);
for (const [invalid, reason] of [[{path:"missing"},"missing"], [{scoreField:"title"},"already exists"]]) {
  let error;
  try {
    c.aggregate([{$semanticRerank: {...args, ...invalid}}]).toArray();
  } catch (e) { error = e; }
  check.ok(error && String(error).includes(reason), "expected stage error: " + reason);
}
print("Real-model MongoDB rerank e2e passed");
