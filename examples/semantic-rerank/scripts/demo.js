// Each row defines a labeled query, a product family and two competing uses.
const products = [
  ["jacket","waterproof shell for a warm summer hike","Light waterproof rain shell with vented seams for warm weather","Insulated down coat for freezing winter camps"],
  ["lamp","camp light for reading without waking a tent mate","Low intensity red reading beam with a quiet switch","Floodlight for illuminating an entire campsite"],
  ["stove","compact camp stove for quickly boiling drinking water","Fast water boiler with an insulated narrow pot","Wide simmer plate for slowly cooking meals"],
  ["boots","boots for crossing streams without getting wet feet","Waterproof lining keeps feet dry in shallow streams","Breathable mesh drains water and lets air through"],
  ["pack","small pack for carrying water while running","Light running vest with a drinking bladder","Heavy frame pack with room for a week's supplies"],
  ["gloves","warm gloves that let me operate a phone","Conductive fingertips work on touchscreens in cold weather","Thick mittens for extended exposure to snow"],
  ["bottle","keep coffee hot during a long commute","Vacuum flask with insulated lid for hot drinks","Soft water pouch folds flat after use"],
  ["mat","sleeping pad for frozen ground","Thick closed-cell insulation blocks heat loss on snow","Airy summer sleeping mat for warm beaches"],
];
const support = [
  ["backup","restore one collection from a backup","Select the namespace when running mongorestore to recover one collection.","Create a collection backup using mongodump."],
  ["index","remove a single obsolete index","Use dropIndex with the specific index name.","List all indexes to inspect the current definitions."],
  ["replication","replace a failed secondary without changing the primary","Remove the failed secondary and add its replacement.","Step down the primary to trigger a new election."],
  ["queries","find why an aggregation scans the entire collection","Inspect executionStats for COLLSCAN and compare filter fields to indexes.","List the largest collections by storage size."],
  ["users","rotate an existing database user's password","Update the existing user's password while preserving roles.","Create a new database user with read-only access."],
  ["storage","recover disk space after deleting many documents","Evaluate compact and its free-space estimate for the collection.","Measure the size of the oplog before increasing retention."],
  ["monitoring","investigate slow writes during checkpoints","Compare checkpoint duration with write latency and disk I/O.","Monitor client read latency and network traffic."],
  ["migration","verify migrated data before switching clients","Compare record counts and checksums on source and destination.","Change the connection string to route clients to the destination."],
];
// Combine distinct use cases with operational contexts to make reproducible fixtures.
const adjacentArticles = [
  ["Inspect the archive manifest to list included namespaces.","Compare oplog retention with the backup schedule.","Verify checksums of archive files before off-site transfer."],
  ["Compare index usage statistics across nodes.","Build a compound index for a common filter.","Check uniqueness violations before creating an index."],
  ["Measure replication lag from optime timestamps.","Change the election priority of an existing secondary.","Check disk space before an initial sync."],
  ["Read the slow query log to locate expensive operations.","Compare two hint choices for the same query.","Record the number of documents returned by each stage."],
  ["Audit effective roles for an application account.","Remove a departed employee's database account.","Grant read access to a reporting database."],
  ["Estimate storage growth from recent collection statistics.","Compare compressed and logical collection sizes.","Monitor temporary files written by blocking sorts."],
  ["Graph replication lag alongside secondary CPU usage.","Inspect the connection pool during traffic spikes.","Locate long-running reads using current operations."],
  ["Plan a maintenance window for a cutover.","Estimate network throughput before copying the source.","Resume an interrupted bulk import from its checkpoint."],
];
const otherProducts = [
  ["Windbreaker for dry breezy ridgelines","Breathable fleece for cool evenings","Waxed heavy canvas coat for daily wear"],
  ["Compact keychain light for emergency use","Broad beam lantern for shared meals","Long-range spotlight for trail navigation"],
  ["Portable grill for family cookouts","Solid fuel emergency cooker","Heavy cast iron pot for an open fire"],
  ["Insulated boots for deep snow","Thin climbing shoes for rock faces","Stiff boots for carrying heavy loads"],
  ["Waterproof roll-top bag for canoe trips","Padded camera bag for day hikes","Duffel for hauling gear to base camp"],
  ["Fingerless gloves for summer cycling","Leather gloves for rope handling","Waterproof overmitts for wet snow"],
  ["Rigid bottle for bicycle cages","Soft flask for trail running","Wide-mouth jug for a camp kitchen"],
  ["Folding foam seat for rest breaks","Compact inflatable mat for warm summer nights","Firm exercise mat for indoor use"],
];
const finishes = ["compact", "standard", "reinforced", "adjustable", "ultralight"];
const environments = ["on a single-node test deployment", "on a production replica set", "during a staged upgrade"];
const search = process.env.DEMO_MODE === "search";
const topics = search ? support : products;
const coll = db.getSiblingDB("rerank_demo").getCollection(search ? "support" : "products");
const docs = [];
const cases = [];
for (const [i, [name, query, relevant, competing]] of topics.entries()) {
  const count = search ? 15 : 25;
  const target = i === 0 ? 0 : count - 2;
  for (let j = 0; j < count; j++) {
    const label = search ? ["Runbook","Incident review","FAQ"] : ["Trail","Summit","Alpine","Expedition","Ridge"];
    const alternatives = [competing, ...(search ? adjacentArticles[i] : otherProducts[i])];
    const detail = j === target ? relevant : alternatives[j % alternatives.length];
    const variant = search ? environments[j % 3] : finishes[Math.floor(j / 5)];
    const title = label[j % label.length] + " " + name + " " + (j + 1);
    const body = search ? detail + " Scope: " + variant + "."
                        : detail + ". Available in the " + variant + " edition.";
    const tier = Math.floor(j / 5);
    const price = j % 5 === 3 || j === target ? 45 + tier * 10 + (i % 3) * 5
                                              : 115 + tier * 25 + (j % 5) * 15 + (i % 4) * 5;
    docs.push({
      _id:i*count+j,
      title,
      category:name,
      ...(search ? {} : {price}),
      details:{description:body},
    });
  }
  cases.push({query,category:name,target:i*count+target});
}
coll.insertMany(docs);
if (search) {
  const deadline = Date.now() + 180000;
  while (true) {
    try {
      coll.createSearchIndex("demo", {mappings:{dynamic:true}});
      break;
    } catch (e) {
      if (Date.now() >= deadline) throw e;
      sleep(1000);
    }
  }
  while (!coll.aggregate([{$listSearchIndexes:{name:"demo"}}]).toArray()[0]?.queryable) {
    if (Date.now() >= deadline) throw Error("Search index did not become queryable");
    sleep(1000);
  }
}
function show(test, paths, limit, maxPrice) {
  const match = maxPrice === undefined
    ? {category:test.category}
    : {category:test.category, price:{$lte:maxPrice}};
  const upstream = search ? [
    {$search:{index:"demo",text:{query:test.category+" "+test.query,path:["title","details.description"]}}},
    {$set:{initialScore:{$meta:"searchScore"}}}, {$sort:{initialScore:-1,_id:1}}
  ] : [{$match:match}, {$sort:{_id:1}}];
  const baseline = coll.aggregate([...upstream,{$limit:limit}]).toArray();
  if (!baseline.length) throw Error("No candidates for " + test.query);
  const start = Date.now();
  const suffix = search ? [{$set:{preservedScore:{$meta:"searchScore"}}}] : [];
  const ranked = coll.aggregate([...upstream,{$semanticRerank:{
    query:{text:test.query},path:paths,numDocsToRerank:limit,scoreField:"relevance"
  }}, ...suffix]).toArray();
  const elapsed = Date.now() - start;
  const check = require("node:assert/strict");
  if (search) ranked.forEach(doc => check.equal(doc.preservedScore, doc.initialScore));
  if (maxPrice !== undefined) {
    check.ok(baseline.length < 25, "expected price filter to narrow candidates");
    ranked.forEach(doc => check.ok(doc.price <= maxPrice, "returned product exceeded maxPrice"));
  }
  ranked.forEach((doc, i) => check.ok(i === 0 || ranked[i-1].relevance >= doc.relevance));
  const ids = rows => rows.map(d=>d._id).sort((a,b)=>a-b);
  check.equal(JSON.stringify(ids(baseline)),JSON.stringify(ids(ranked)));
  const position = rows => rows.findIndex(d=>d._id === test.target)+1 || "outside window";
  const result = {
    query:test.query,
    paths,
    ...(maxPrice !== undefined ? {maxPrice} : {}),
    candidates:baseline.length,
    elapsedMs:elapsed,
    targetId:test.target,
    before:position(baseline),
    after:position(ranked),
    firstFive: baseline.slice(0,5).map((row,i)=>({
      before:row.title,
      after:ranked[i].title,
      ...(search ? {} : {price:ranked[i].price}),
      score:ranked[i].relevance,
    })),
  };
  printjson(result);
  return result;
}
for (const test of cases) {
  if (!search) show(test,"title",25);
  show(test,["title","details.description"],search ? 50 : 25);
}
if (!search) {
  const check = require("node:assert/strict");
  const undersized = show(cases[1],["title","details.description"],5);
  check.equal(undersized.after, "outside window");
  const filteredLamp = show(cases[1],["title","details.description"],5,100);
  check.equal(filteredLamp.before, 5);
  check.ok(typeof filteredLamp.after === "number" && filteredLamp.after < filteredLamp.before);
  const filteredGloves = show(cases[5],["title","details.description"],5,100);
  check.equal(filteredGloves.before, 5);
  check.equal(filteredGloves.after, 1);
  show(cases[0],["title","details.description"],25,100);
}
