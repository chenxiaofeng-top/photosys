import assert from "node:assert/strict";
import { test } from "node:test";
import { setImmediate } from "node:timers/promises";
import { effectScope, ref } from "vue";
import { mockIPC, clearMocks } from "@tauri-apps/api/mocks";
import { progressEstimate, useAiIndexing } from "../src/aiIndexing.ts";

function status(kind, scanId, patch = {}) {
  return { modelId: kind, scanId, writable: true, enabled: false, needsRebuild: false,
    running: false, queued: false, total: 100, indexed: 0, pending: 100, failed: 0, reused: 0, ...patch };
}

async function setup(t, options = {}) {
  globalThis.window = { crypto: globalThis.crypto };
  const calls = [];
  const pending = [];
  const changes = [];
  const scan = ref(1);
  const directory = ref("album");
  const busy = ref(true);
  const scope = effectScope();
  t.after(() => { scope.stop(); clearMocks(); delete globalThis.window; });
  mockIPC((cmd, args) => {
    calls.push(cmd);
    const kind = cmd.startsWith("ai_") ? "search" : "people";
    if (cmd === "ai_model_status") {
      return { modelId: args.kind, activeModelId: args.kind, activeReady: options.missing !== args.kind };
    }
    if (cmd.endsWith("_index_status")) return status(kind, args.scanId, options[kind]);
    if (cmd.endsWith("_cancel_index")) return;
    if (cmd.includes("_update_")) {
      return new Promise((resolve, reject) => pending.push({ cmd, args, resolve, reject }));
    }
    throw new Error(`unexpected IPC ${cmd}`);
  });
  const indexes = scope.run(() => useAiIndexing(scan, directory, busy,
    () => changes.push("content"), () => changes.push("people")));
  busy.value = false;
  await setImmediate();
  return { indexes, calls, pending, changes, scan, directory, busy };
}

test("speed and ETA wait for data and report only current work", () => {
  assert.equal(progressEstimate(0, 50, 1000), "");
  assert.equal(progressEstimate(10, 50, 0), "");
  assert.equal(progressEstimate(1, 0, 1000), "");
  assert.equal(progressEstimate(32, 265, 10000), "处理速度 3.2 张/秒，预计剩余 1 分 23 秒");
});

test("one combined call, independent cancellation, terminal progress and errors", async t => {
  const { indexes, pending, changes, calls } = await setup(t);
  assert.equal(indexes.canStartBoth(), true);
  const run = indexes.startBoth();
  await indexes.startBoth();
  await indexes.people.start();
  assert.equal(pending.length, 1);
  const { cmd, args, resolve } = pending[0];
  assert.equal(cmd, "ai_update_both_indexes");
  assert.equal(args.scanId, 1);
  args.contentProgress.onmessage(status("search", 1, { running: true, indexed: 7, pending: 93 }));
  args.peopleProgress.onmessage(status("people", 1, { running: true, queued: true }));
  assert.equal(indexes.content.state.status.indexed, 7);
  assert.equal(indexes.people.state.status.queued, true);
  await indexes.content.stop();
  assert.deepEqual(calls.filter(cmd => cmd.includes("cancel")), ["ai_cancel_index"]);
  const content = status("search", 1, { enabled: true, indexed: 8, pending: 92 });
  const people = status("people", 1, { enabled: true, indexed: 98, failed: 2, pending: 0 });
  args.contentProgress.onmessage(content);
  assert.equal(indexes.content.state.running, false);
  assert.equal(indexes.content.state.stopped, true);
  assert.equal(indexes.people.state.running, true);
  resolve({ content, people, contentError: null, peopleError: "人物任务出错" });
  await run;
  assert.deepEqual(changes, ["content", "people"]);
  assert.equal(indexes.people.state.error, "人物任务出错");
  assert.equal(indexes.content.state.error, "");
  assert.equal(indexes.canStartBoth(), true);
  args.peopleProgress.onmessage(status("people", 1, { running: true }));
  assert.equal(indexes.people.state.status.indexed, 98);
});

test("a write error is visible immediately while the other index continues", async t => {
  const { indexes, pending, changes } = await setup(t);
  const run = indexes.startBoth();
  const content = status("search", 1, { taskError: "内容索引写入失败" });
  pending[0].args.contentProgress.onmessage(content);
  assert.equal(indexes.content.state.error, content.taskError);
  assert.equal(indexes.people.state.running, true);
  pending[0].resolve({ content, contentError: content.taskError, people: status("people", 1) });
  await run;
  assert.deepEqual(changes, ["content", "people"]);
});

test("unchanged scans skip updates but deleted photos still trigger pruning", async t => {
  const done = { enabled: true, indexed: 100, pending: 0 };
  const { pending } = await setup(t, { search: done, people: { ...done, needsPrune: true } });
  assert.deepEqual(pending.map(job => job.cmd), ["people_update_index"]);
  assert.equal(pending[0].args.automatic, true);
});

test("missing models and read-only indexes keep the independent action available", async t => {
  const { indexes, pending } = await setup(t, { missing: "people" });
  await indexes.startBoth();
  assert.equal(pending.length, 0);
  indexes.people.state.model = { activeModelId: "people", activeReady: true };
  indexes.people.state.status = status("people", 1, { writable: false });
  assert.equal(indexes.canStartBoth(), false);
  assert.equal(indexes.content.canStart(), true);
  indexes.people.state.status = status("people", 1);
  indexes.people.state.editing = true;
  assert.equal(indexes.canStartBoth(), false);
});

test("stop all and switching albums reject late channels and stale results", async t => {
  const { indexes, calls, pending, changes, scan } = await setup(t);
  const run = indexes.startBoth();
  indexes.stopBoth();
  indexes.stopBoth();
  assert.deepEqual(calls.filter(cmd => cmd.includes("cancel")), ["ai_cancel_index", "people_cancel_index"]);
  scan.value = 2;
  await setImmediate();
  const content = status("search", 1, { enabled: true });
  pending[0].args.contentProgress.onmessage(content);
  pending[0].resolve({ content, people: status("people", 1), contentError: "old" });
  await run;
  assert.equal(indexes.content.state.status.scanId, 2);
  assert.equal(indexes.content.state.error, "");
  assert.equal(indexes.people.state.status.scanId, 2);
  assert.deepEqual(changes, []);
});

test("a stop sent before registration retries exactly once on the first queued event", async t => {
  const { indexes, calls, pending } = await setup(t);
  const run = indexes.startBoth();
  await indexes.people.stop();
  const job = pending[0];
  job.args.peopleProgress.onmessage(status("people", 1, { running: true, queued: true }));
  job.args.peopleProgress.onmessage(status("people", 1, { running: true }));
  assert.deepEqual(calls.filter(cmd => cmd.includes("cancel")), ["people_cancel_index", "people_cancel_index"]);
  job.resolve({ content: status("search", 1), people: status("people", 1) });
  await run;
  assert.equal(indexes.people.state.stopped, true);
  assert.equal(indexes.people.state.running, false);
});

test("switching one model invalidates only its own pending channel", async t => {
  const { indexes, changes, pending } = await setup(t);
  const run = indexes.startBoth();
  indexes.people.reset();
  const stale = status("people", 1, { enabled: true, indexed: 99, pending: 1 });
  pending[0].args.peopleProgress.onmessage(stale);
  assert.equal(indexes.people.state.status, undefined);
  await setImmediate();
  assert.equal(indexes.people.state.status.indexed, 0);
  assert.equal(indexes.content.state.running, true);
  pending[0].resolve({ content: status("search", 1, { indexed: 100, pending: 0 }),
    people: stale, peopleError: "previous model" });
  await run;
  await setImmediate();
  assert.equal(indexes.content.state.status.indexed, 100);
  assert.equal(indexes.people.state.status.indexed, 0);
  assert.equal(indexes.people.state.error, "");
  assert.deepEqual(changes, ["content"]);
});

test("explicit scans auto-start once, busy cycles never restart a stopped job", async t => {
  const { indexes, busy, calls, pending, scan, directory } = await setup(t,
    { search: { enabled: true }, people: { enabled: true, needsRebuild: true } });
  assert.deepEqual(pending.map(job => job.cmd), ["ai_update_index"]);
  assert.equal(pending[0].args.automatic, true);
  await indexes.content.stop();
  pending[0].resolve(status("search", 1, { enabled: true }));
  await setImmediate();
  const before = calls.length;
  busy.value = true;
  await setImmediate();
  busy.value = false;
  await setImmediate();
  assert.equal(calls.length, before);
  indexes.refreshBoth(true);
  await setImmediate();
  assert.equal(pending.length, 1);
  busy.value = true;
  scan.value = 2;
  busy.value = false;
  await setImmediate();
  assert.equal(pending.length, 1);
  assert.equal(indexes.content.state.stopped, true);
  directory.value = "other album";
  scan.value = 3;
  await setImmediate();
  assert.equal(pending.length, 2);
  assert.equal(pending[1].args.scanId, 3);
  assert.equal(pending[1].args.automatic, true);
});

test("backup only resumes a previously running, non-stopped task", async t => {
  const { indexes, busy, pending } = await setup(t, { search: { enabled: true }, people: { enabled: true } });
  assert.equal(pending.length, 2);
  await indexes.people.stop();
  indexes.beforeBackup();
  busy.value = true;
  for (const job of pending) job.resolve(status(job.cmd.startsWith("ai") ? "search" : "people", 1, { enabled: true }));
  await setImmediate();
  busy.value = false;
  indexes.afterBackup();
  await setImmediate();
  assert.equal(pending.length, 3);
  assert.equal(pending[2].cmd, "ai_update_index");
  assert.equal(pending[2].args.automatic, true);
});
