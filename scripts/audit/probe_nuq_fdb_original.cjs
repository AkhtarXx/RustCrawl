// Runs inside the pinned Firecrawl image alongside the disposable FDB probe.
const assert = require("node:assert/strict");
const { getNuqFdbDatabase } = require("./dist/src/services/worker/nuq-fdb/client.js");
const { TypedNuQFdbQueue, NuQFdbQueue } = require("./dist/src/services/worker/nuq-fdb/queue.js");
const { NuqFdbGroupOps, NuQFdbJobGroup } = require("./dist/src/services/worker/nuq-fdb/groups.js");
const { NuqFdbExternalSlots } = require("./dist/src/services/worker/nuq-fdb/slots.js");

async function run() {
  const [action, namespace] = process.argv.slice(2);
  const queue = new TypedNuQFdbQueue(namespace, {
    hasGroups: false,
    decodeData: value => value,
    decodeReturnvalue: value => value,
  });
  const grouped = () => new TypedNuQFdbQueue(namespace, {
    hasGroups: true,
    finishedQueueName: namespace + "-finished",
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
  } else if (action === "grouped-produce") {
    const gq = grouped();
    const groups = new NuQFdbJobGroup(gq.ks, gq.groupOps);
    const created = await groups.addGroup("orig-group", "test-owner", 60000, { maxConcurrency: 2 });
    assert.equal(created.status, "active");
    const jobs = await gq.addJobs([
      { id: "orig-g1", data: { mode: "single_urls", marker: "upstream grouped" },
        options: { ownerId: "test-owner", priority: 0, groupId: "orig-group" } },
      { id: "orig-g2", data: { mode: "single_urls", marker: "upstream grouped" },
        options: { ownerId: "test-owner", priority: 0, groupId: "orig-group" } },
    ], { teamLimit: 10, queueCap: 100, key: null });
    assert.deepEqual(jobs.map(job => job.status), ["queued", "queued"]);
    const stats = await gq.getGroupNumericStats("orig-group");
    assert.deepEqual(stats, { queued: 2, active: 0, completed: 0, failed: 0, backlog: 0 });
  } else if (action === "read-grouped-result") {
    const gq = grouped();
    const groups = new NuQFdbJobGroup(gq.ks, gq.groupOps);
    const group = await groups.getGroup("orig-group");
    assert.equal(group?.status, "completed");
    assert(group.expiresAt instanceof Date);
    const stats = await gq.getGroupNumericStats("orig-group");
    assert.deepEqual(stats, { queued: 0, active: 0, completed: 1, failed: 1, backlog: 0 });
    const completed = await gq.getGroupJobs("orig-group", "completed");
    assert.equal(completed.length, 1);
    assert.equal(completed[0].status, "completed");
    assert.deepEqual(completed[0].returnvalue, { marker: "rust grouped result" });
    assert.deepEqual(completed[0].data, { mode: "single_urls", marker: "upstream grouped" });
    const failed = await gq.getGroupJobs("orig-group", "failed");
    assert.equal(failed.length, 1);
    assert.equal(failed[0].status, "failed");
    assert.equal(failed[0].failedReason, "rust grouped failure");
    const ongoing = await groups.getOngoingByOwner("test-owner");
    assert(!ongoing.some(entry => entry.id === "orig-group"));
    const finished = new NuQFdbQueue(namespace + "-finished", { hasGroups: false });
    const fin = await finished.getJobToProcess();
    assert(fin && fin.groupId === "orig-group");
    assert.deepEqual(fin.data, {});
    assert.equal(await finished.jobFinish(fin.id, fin.lock, { ok: true }), true);
  } else if (action === "slot-acquire") {
    const slots = new NuqFdbExternalSlots(queue.ks);
    assert.equal(await queue.getTeamActiveCount("test-owner"), 0);
    assert.equal(await slots.acquire("test-owner", "orig-slot", 60000, 1), true);
    assert.equal(await queue.getTeamActiveCount("test-owner"), 1);
  } else if (action === "slot-released") {
    const slots = new NuqFdbExternalSlots(queue.ks);
    assert.equal(await queue.getTeamActiveCount("test-owner"), 0);
    assert.equal(await slots.acquire("test-owner", "orig-slot", 60000, 1), true);
    await slots.release("test-owner", "orig-slot");
    assert.equal(await queue.getTeamActiveCount("test-owner"), 0);
  } else {
    throw new Error("Unknown probe action");
  }
  process.stdout.write(JSON.stringify({ passed: action }) + "\n");
}

run().then(() => process.exit(0), error => {
  console.error(error);
  process.exit(1);
});
