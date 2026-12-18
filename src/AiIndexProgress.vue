<script setup lang="ts">
import { computed } from "vue";
import { ElButton } from "element-plus";
import type { AiIndexing } from "./aiIndexing";

const props = defineProps<{ label: string; job: AiIndexing["content"] | AiIndexing["people"] }>();
const state = computed(() => props.job.state);
const status = computed(() => state.value.status);
const phase = computed(() => {
  if (state.value.stopping) return "正在停止";
  if (state.value.running) return status.value?.queued ? "排队中" : "处理中";
  if (state.value.error) return "出错";
  if (state.value.stopped) return "已停止";
  if (status.value?.needsRebuild) return "等待重建";
  if (!status.value?.enabled) return "未建立";
  return status.value.pending ? "待更新" : "已完成";
});
</script>

<template>
  <div class="task">
    <div class="counts">
      <strong>{{ label }} · {{ phase }}</strong>
      <span v-if="status">成功 {{ status.indexed }} / {{ status.total }} 张 · 待处理 {{ status.pending }} 张 · 失败 {{ status.failed }} 张</span>
      <span v-if="state.running && !state.stopping && !status?.queued">{{ state.estimate || (status?.pending ? "正在估算剩余时间…" : "正在保存…") }}</span>
    </div>
    <ElButton v-if="state.running" :disabled="state.stopping" @click="job.stop()">停止{{ label }}</ElButton>
    <progress v-if="state.running && status?.total" :aria-label="label + '进度'" :value="status.indexed + status.failed" :max="status.total"></progress>
    <span v-if="state.error" class="error" role="alert">{{ state.error }}</span>
  </div>
</template>

<style scoped>
.task { display: grid; grid-template-columns: minmax(0, 1fr) auto; gap: .4rem .75rem; align-items: center; font-size: .875rem; }
.counts { display: flex; flex-wrap: wrap; gap: .25rem .8rem; }
.task strong { color: var(--text); }
.task progress, .task .error { grid-column: 1 / -1; width: 100%; overflow-wrap: anywhere; accent-color: var(--accent); }
</style>
