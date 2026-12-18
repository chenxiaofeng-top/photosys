import { Channel, invoke } from "@tauri-apps/api/core";
import { onScopeDispose, ref, shallowReactive, watch, type Ref } from "vue";
import type { IndexStatus, ModelStatus } from "./aiSearch";
import type { PeopleStatus } from "./people";

type Status = IndexStatus | PeopleStatus;
interface JointResult {
  content: IndexStatus;
  people: PeopleStatus;
  contentError: string | null;
  peopleError: string | null;
}

export function progressEstimate(completed: number, pending: number, elapsedMs: number) {
  if (completed <= 0 || pending <= 0 || elapsedMs < 1000) return "";
  const speed = completed * 1000 / elapsedMs;
  const seconds = Math.ceil(pending / speed);
  const minutes = Math.floor(seconds / 60);
  const hours = Math.floor(minutes / 60);
  const duration = hours ? `${hours} 小时 ${minutes % 60} 分`
    : minutes ? `${minutes} 分 ${seconds % 60} 秒` : `${seconds} 秒`;
  return `处理速度 ${speed < 0.1 ? "低于 0.1" : speed.toFixed(1)} 张/秒，预计剩余 ${duration}`;
}

// The library owns both tasks. Changing tabs must neither start another task
// nor disconnect a progress channel while the other tab is hidden.
export function useAiIndexing(scanId: Ref<number | undefined>, directory: Ref<string>, busy: Ref<boolean>,
  contentUpdated: () => void, peopleUpdated: () => void) {
  const joint = ref(false);
  const showBoth = ref(false);

  function task<S extends Status>(kind: "search" | "people", updated: () => void) {
    const prefix = kind === "search" ? "ai" : "people";
    const state = shallowReactive({
      model: undefined as ModelStatus | undefined, modelBusy: false, modelError: "",
      status: undefined as S | undefined, error: "", estimate: "",
      running: false, stopping: false, stopped: false, editing: false,
      refreshing: false, requested: undefined as "auto" | "status" | undefined,
      generation: 0,
    });
    let modelRequest = 0;
    let resumeAfterBackup = false;

    async function inspect(modelId?: string) {
      const request = ++modelRequest;
      state.modelBusy = true;
      try {
        const model = await invoke<ModelStatus>("ai_model_status", { kind, modelId });
        if (request === modelRequest) state.model = model;
      } catch (cause) {
        if (request === modelRequest) state.modelError = String(cause);
      } finally {
        if (request === modelRequest) state.modelBusy = false;
      }
    }

    function reset(previousId?: number, sameAlbum = false) {
      if (previousId !== undefined && state.running && !state.stopping)
        void invoke(`${prefix}_cancel_index`, { scanId: previousId }).catch(() => {});
      state.generation++;
      state.status = undefined;
      state.error = state.estimate = "";
      state.stopping = state.running = state.refreshing = false;
      if (!sameAlbum) state.stopped = false;
      resumeAfterBackup = false;
      state.requested = scanId.value === undefined ? undefined : "status";
    }

    function refresh(automatic = false) {
      if (scanId.value === undefined) return;
      if (automatic) state.requested = "auto";
      else state.requested ??= "status";
    }

    function canStart() {
      return scanId.value !== undefined && !busy.value && !joint.value && !state.editing
        && !state.running && !state.refreshing && !state.requested && !state.modelBusy
        && !!state.model?.activeReady && !!state.status?.writable && !state.status.running
        && state.status.modelId === state.model.activeModelId;
    }

    // Only explicit library events enqueue work. A generic busy -> idle
    // transition (favorites, exports, etc.) can only release an existing request.
    watch([scanId, () => state.requested, busy, joint, () => state.editing, () => state.running,
      () => state.refreshing, () => state.modelBusy], async () => {
      const id = scanId.value;
      if (!state.requested || id === undefined || busy.value || (joint.value && state.requested === "auto") || state.editing
        || state.running || state.refreshing || state.modelBusy) return;
      const automatic = state.requested === "auto" && !state.stopped;
      state.requested = undefined;
      state.refreshing = true;
      const token = state.generation;
      try {
        const value = await invoke<S>(`${prefix}_index_status`, { scanId: id });
        if (token !== state.generation || value.scanId !== id) return;
        state.status = value;
        state.refreshing = false;
        if (automatic && (value.pending > 0 || value.needsPrune) && value.enabled
          && !value.needsRebuild && value.writable && state.model?.activeReady) {
          if (busy.value || state.editing || state.modelBusy || state.requested) refresh(true);
          else void start(true);
        }
      } catch (cause) {
        if (token === state.generation) state.error = String(cause);
      } finally {
        if (token === state.generation) state.refreshing = false;
      }
    });

    function begin(automatic: boolean) {
      const token = ++state.generation;
      const id = scanId.value;
      const previousFailures = automatic ? state.status?.failed ?? 0 : 0;
      state.running = true;
      state.stopped = state.stopping = false;
      state.error = state.estimate = "";
      let started: number | undefined;
      let registered = false;
      let finished = false;
      function finish(value?: S, error?: string | null) {
        if (token !== state.generation || (value && value.scanId !== id)) return;
        if (error) state.error = error;
        if (finished) return;
        finished = true;
        if (value) state.status = value;
        else refresh();
        state.running = state.stopping = false;
        state.estimate = "";
        updated();
      }
      const progress = new Channel<S>((value) => {
        if (finished || token !== state.generation || value.scanId !== id) return;
        if (!value.running) return finish(value, value.taskError);
        // A click during the initial status read can arrive before Rust has
        // registered the job. Retry once at its first queued/running event.
        if (!registered && state.stopping) void sendCancel(token);
        registered = true;
        state.status = value;
        if (value.queued) return;
        // The first running event precedes model loading and reuse accounting.
        // Exclude queue time, reused photos and failures skipped on auto updates.
        const now = performance.now();
        started ??= now;
        state.estimate = progressEstimate(value.indexed + value.failed - value.reused - previousFailures,
          value.pending, now - started);
      });
      return { progress, finish };
    }

    async function start(automatic = false) {
      if (!canStart()) return;
      const run = begin(automatic);
      try {
        run.finish(await invoke<S>(`${prefix}_update_index`, {
          scanId: scanId.value, automatic, progress: run.progress,
        }));
      } catch (cause) { run.finish(undefined, String(cause)); }
    }

    async function sendCancel(token: number) {
      try { await invoke(`${prefix}_cancel_index`, { scanId: scanId.value }); }
      catch (cause) {
        if (token !== state.generation || !state.running) return;
        state.stopped = state.stopping = false;
        state.error = String(cause);
      }
    }

    async function stop() {
      if (!state.running || state.stopping) return;
      state.stopping = state.stopped = true;
      await sendCancel(state.generation);
    }

    void inspect();
    return {
      state, inspect, refresh, canStart, begin, start, stop, reset,
      beforeBackup() { resumeAfterBackup = state.running && !state.stopped; },
      afterBackup() { refresh(resumeAfterBackup && !state.stopped); resumeAfterBackup = false; },
    };
  }

  const content = task<IndexStatus>("search", contentUpdated);
  const people = task<PeopleStatus>("people", peopleUpdated);
  function refreshBoth(automatic = false) {
    content.refresh(automatic);
    people.refresh(automatic);
  }
  function reset(previousId?: number, sameAlbum = false) {
    joint.value = showBoth.value = false;
    content.reset(previousId, sameAlbum);
    people.reset(previousId, sameAlbum);
  }
  let album: string | undefined;
  watch(scanId, (next, previous) => {
    // A refresh assigns a new scan ID even in the same directory.
    reset(previous, next !== undefined && album === directory.value);
    album = next === undefined ? undefined : directory.value;
    refreshBoth(true);
  }, { immediate: true, flush: "sync" });
  onScopeDispose(() => reset(scanId.value));

  function canStartBoth() { return content.canStart() && people.canStart(); }
  async function startBoth() {
    if (!canStartBoth()) return;
    joint.value = showBoth.value = true;
    const id = scanId.value;
    const a = content.begin(false);
    const b = people.begin(false);
    try {
      const result = await invoke<JointResult>("ai_update_both_indexes", {
        scanId: id, contentProgress: a.progress, peopleProgress: b.progress,
      });
      a.finish(result.content, result.contentError);
      b.finish(result.people, result.peopleError);
    } catch (cause) {
      a.finish(undefined, String(cause));
      b.finish(undefined, String(cause));
    } finally {
      if (scanId.value === id) joint.value = false;
    }
  }
  return {
    content, people, canStartBoth, startBoth, refreshBoth,
    get showBoth() { return showBoth.value || (content.state.running && people.state.running); },
    stopBoth() { void content.stop(); void people.stop(); },
    beforeBackup() { content.beforeBackup(); people.beforeBackup(); },
    afterBackup() { content.afterBackup(); people.afterBackup(); },
  };
}

export type AiIndexing = ReturnType<typeof useAiIndexing>;
