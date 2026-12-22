// Runs inside the pinned Firecrawl image alongside the disposable FDB probe.
const assert = require("node:assert/strict");
const { getNuqFdbDatabase } = require("./dist/src/services/worker/nuq-fdb/client.js");
const { TypedNuQFdbQueue } = require("./dist/src/services/worker/nuq-fdb/queue.js");
const { NuqFdbGroupOps, NuQFdbJobGroup } = require("./dist/src/services/worker/nuq-fdb/groups.js");

async function run() {
  const [action, namespace] = process.argv.slice(2);
  const queue = new TypedNuQFdbQueue(namespace, {
    hasGroups: false,
    decodeData: value => value,
    decodeReturnvalue: value => value,
  });
  if (action === "produce") {
    const job = await queue.addJob(
      "original-producer", { marker: "upstream payload" },
      { ownerId: "test-owner", priority: 2, bypassGate: true },
      { teamLimit: null, queueCap: 100 },
    );
    assert.equal(job.status, "queued");
  } else if (action === "read-rust-result") {
    const job = await queue.getJob("original-producer");
    assert.equal(job?.status, "completed");
    assert.deepEqual(job.data, { marker: "upstream payload" });
    assert.deepEqual(job.returnvalue, { marker: "rust result" });
  } else if (action === "consume") {
    const job = await queue.getJobToProcess();
    assert.equal(job?.id, "rust-for-original");
    assert.deepEqual(job.data, { marker: "rust payload" });
    assert.equal(await queue.jobFinish(job.id, job.lock, { marker: "upstream result" }), true);
    const completed = await queue.getJob(job.id);
    assert.equal(completed?.status, "completed");
    assert.deepEqual(completed.returnvalue, { marker: "upstream result" });
  } else if (action === "groups") {
    const groups = new NuQFdbJobGroup(queue.ks, new NuqFdbGroupOps(queue.ks, null));
    const rustGroup = await groups.getGroup("rust-group");
    assert.equal(rustGroup?.status, "active");
    assert.equal(rustGroup.ttl, 2000);
    assert.equal(rustGroup.maxConcurrency, 3);
    const active = await groups.getOngoingByOwner("test-owner");
    assert(active.some(group => group.id === "rust-group"));
    assert(await groups.cancelGroup("rust-group"));
    const originalGroup = await groups.addGroup("original-group", "test-owner", 4000,
      { maxConcurrency: 5, delaySeconds: 0.25 });
    assert.equal(originalGroup.status, "active");
  } else if (action === "read-cancelled-group") {
    const groups = new NuQFdbJobGroup(queue.ks, new NuqFdbGroupOps(queue.ks, null));
    assert.equal((await groups.getGroup("original-group"))?.status, "cancelled");
    const marker = await getNuqFdbDatabase().doTn(tx => tx.get(queue.ks.taskGroupCancel("original-group")));
    assert(Buffer.isBuffer(marker) && marker.length === 0);
    const active = await groups.getOngoingByOwner("test-owner");
    assert.deepEqual(active, []);
  } else {
    throw new Error("Unknown probe action");
  }
  process.stdout.write(JSON.stringify({ passed: action }) + "\n");
}

run().then(() => process.exit(0), error => {
  console.error(error);
  process.exit(1);
});
