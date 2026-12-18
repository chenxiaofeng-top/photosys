<script setup lang="ts">
import { Channel, invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { onBeforeUnmount, onMounted, ref, watch, computed, toRef } from "vue";
import { ElButton, ElIcon, ElDialog } from "element-plus";
import { MagicStick, Setting } from "@element-plus/icons-vue";
import "element-plus/es/components/button/style/css";
import "element-plus/es/components/icon/style/css";
import { formatBytes } from "./formatBytes";
import type { ModelStatus, ModelOption } from "./aiSearch";
import type { AiIndexing } from "./aiIndexing";
import AiIndexProgress from "./AiIndexProgress.vue";
import "element-plus/es/components/dialog/style/css";

const props = defineProps<{ scanId?: number; libraryBusy: boolean; modelKind?: "search" | "people"; indexes: AiIndexing }>();
const peopleModel = computed(() => props.modelKind === "people");
const settingsId = computed(() => peopleModel.value ? "people-ai-settings" : "ai-settings-body");
const directoryId = computed(() => peopleModel.value ? "people-model-directory" : "ai-model-directory");
const emit = defineEmits<{ modelChanged: []; storageBusyChange: [busy: boolean]; openPeopleModel: [] }>();
const current = peopleModel.value ? props.indexes.people : props.indexes.content;
const model = toRef(current.state, "model");
const modelTask = toRef(current.state, "modelBusy");
const modelError = toRef(current.state, "modelError");
const indexTask = toRef(current.state, "running");
const displayedIndex = toRef(current.state, "status");
const index = computed(() => peopleModel.value ? undefined : props.indexes.content.state.status);
const bothRunning = computed(() => props.indexes.content.state.running && props.indexes.people.state.running);
const showProgress = computed(() => props.indexes.showBoth || props.indexes.content.state.running
  || props.indexes.people.state.running || current.state.stopped || !!current.state.error);
const singleLabel = computed(() => {
  const status = displayedIndex.value;
  if (status?.needsRebuild) return peopleModel.value ? "重建人物索引" : "重建内容索引";
  if (current.state.stopped && status?.pending) return peopleModel.value ? "继续人物分析" : "继续内容索引";
  if (!status?.enabled) return peopleModel.value ? "建立人物索引" : "建立内容索引";
  if (status.failed) return peopleModel.value ? "更新分析 / 重试失败项" : "更新索引 / 重试失败项";
  return peopleModel.value ? "更新分析" : "更新索引";
});
const catalog = ref<ModelOption[]>([]);
const selectedModelId = ref("");
const selectedModel = computed(() => catalog.value.find(m => m.id === selectedModelId.value));
const activeModel = computed(() => catalog.value.find(m => m.id === model.value?.activeModelId));
const pendingSelection = computed(() => selectedModelId.value !== model.value?.activeModelId);
watch(model, value => { if (value) selectedModelId.value = value.modelId; }, { immediate: true });
const confirmOpen = ref(false);
const affectedCount = ref<number>();
const switchNotice = computed(() => peopleModel.value
  ? '更换后需要重新计算人脸特征。系统尽量保留人物名称和人工归属，无法可靠对应的人脸会提示核对。点击“重建人物索引”开始，可停止后继续。'
  : '更换后需要重新建立照片内容索引。重建前，仅能搜索与新模型兼容的已索引照片；可继续按文件名浏览和搜索。点击“重建内容索引”开始，可停止后继续。');
const open = ref(false);
const source = ref<"mirror" | "official">("mirror");
const optimizingStorage = ref(false);
const storageOptimized = ref(false);
const storageError = ref("");
const canOptimizeStorage = computed(() => index.value?.canOptimizeStorage === true && !index.value.running
  && !props.libraryBusy && !indexTask.value && !props.indexes.people.state.running && !modelTask.value && !optimizingStorage.value);
const cancelling = ref(false);
const indexError = ref("");
interface Progress { phase: "downloading" | "verifying" | "testing" | "importing"; file: string; downloaded: number; total: number; source: "mirror" | "official" }
const progress = ref<Progress>();
const issuePage = ref(0);
const issues = ref<{ page: number; total: number; items: { path: string; reason: string }[] }>();
const issuesOpen = ref(false);
let mounted = true;
type DevicePreference = "auto" | "cpu";
interface InferenceStatus {
  supportsDirectml: boolean;
  current: DevicePreference;
  saved: DevicePreference;
  sessions: { directml: boolean; fallback: string | null }[];
}
const inference = ref<InferenceStatus>();
const deviceSaving = ref(false);
const deviceError = ref("");
let deviceRequest = 0;
let unlistenDevice: UnlistenFn | undefined;
const deviceStatus = computed(() => {
  const sessions = inference.value?.sessions ?? [];
  if (!sessions.length) return "尚未加载";
  const directml = sessions.filter(session => session.directml).length;
  if (!directml) return "CPU";
  return directml === sessions.length ? "DirectML（GPU 优先）" : "DirectML + CPU";
});
const fallbackReasons = computed(() =>
  [...new Set(inference.value?.sessions.flatMap(session => session.fallback ?? []) ?? [])]
);

async function loadInferenceStatus() {
  const request = ++deviceRequest;
  try {
    const value = await invoke<InferenceStatus>("ai_inference_status", { kind: props.modelKind });
    if (mounted && request === deviceRequest) inference.value = value;
  } catch (cause) {
    if (mounted && request === deviceRequest) deviceError.value = String(cause);
  }
}

async function watchInferenceStatus() {
  try {
    const unlisten = await listen("ai-inference-changed", () => void loadInferenceStatus());
    if (!mounted) {
      unlisten();
      return;
    }
    unlistenDevice = unlisten;
  } catch (cause) {
    if (mounted) deviceError.value = String(cause);
  }
  if (mounted) await loadInferenceStatus();
}

async function setInferencePreference(event: Event) {
  const select = event.target as HTMLSelectElement;
  const preference = select.value as DevicePreference;
  select.value = inference.value?.saved ?? "auto";
  deviceSaving.value = true;
  deviceError.value = "";
  try {
    await invoke("ai_set_inference_preference", { preference });
    await loadInferenceStatus();
  } catch (cause) {
    if (mounted) deviceError.value = String(cause);
  } finally {
    deviceSaving.value = false;
  }
}

async function selectModel() {
  modelError.value = "";
  confirmOpen.value = false;
  await current.inspect(selectedModelId.value);
}
async function prepareActivation() {
  modelError.value = ""; modelTask.value = true;
  const scanId = props.scanId; const id = selectedModelId.value;
  try {
    affectedCount.value = scanId === undefined ? undefined : await invoke<number>("ai_model_change_impact", { scanId, kind: props.modelKind, modelId: id });
    if (mounted && scanId === props.scanId && id === selectedModelId.value) confirmOpen.value = true;
  } catch (cause) { modelError.value = String(cause); }
  finally { modelTask.value = false; }
}
async function activateModel() {
  modelTask.value = true; modelError.value = "";
  try {
    model.value = await invoke<ModelStatus>("ai_activate_model", { kind: props.modelKind, modelId: selectedModelId.value });
    confirmOpen.value = false;
    current.reset();
    emit("modelChanged");
  } catch (cause) { modelError.value = String(cause); }
  finally { modelTask.value = false; }
}
async function openModelSource() {
  try { await invoke("ai_open_model_source", { kind: props.modelKind, modelId: selectedModelId.value }); }
  catch (cause) { modelError.value = String(cause); }
}

async function chooseDirectory() {
  modelTask.value = true;
  modelError.value = "";
  try {
    const directory = await invoke<string | null>("choose_folder", { title: "选择 AI 模型安装目录（多个相册可以共用）" });
    if (directory) {
      const active = await invoke<ModelStatus>("ai_set_model_directory", { directory, kind: props.modelKind });
      if (selectedModelId.value && selectedModelId.value !== active.modelId) await current.inspect(selectedModelId.value);
      else model.value = active;
      // The people model inherits the search directory until explicitly configured.
      const people = props.indexes.people;
      if (!peopleModel.value && !people.state.modelBusy) void people.inspect(people.state.model?.modelId);
      current.reset();
      emit("modelChanged");
    }
  } catch (cause) { modelError.value = String(cause); }
  finally { modelTask.value = false; }
}

async function install(offline: boolean) {
  modelTask.value = true;
  modelError.value = "";
  progress.value = undefined;
  let receiving = true;
  try {
    const packagePath = offline ? await invoke<string | null>("ai_choose_model_package") : null;
    if (offline && !packagePath) return;
    model.value = await invoke<ModelStatus>("ai_install_model", {
      source: source.value, package: packagePath, kind: props.modelKind, modelId: selectedModelId.value,
      progress: new Channel<Progress>((update) => { if (mounted && receiving) progress.value = update; }),
    });
  } catch (cause) {
    modelError.value = String(cause);
    await current.inspect(selectedModelId.value);
  } finally {
    receiving = false;
    progress.value = undefined;
    cancelling.value = false;
    modelTask.value = false;
    current.refresh();
  }
}

async function cancelInstall() {
  cancelling.value = true;
  try { await invoke("ai_cancel_install", { kind: props.modelKind }); } catch (cause) { modelError.value = String(cause); }
}

async function optimizeIndexStorage() {
  const scanId = props.scanId;
  if (scanId === undefined || !canOptimizeStorage.value) return;
  storageOptimized.value = false;
  storageError.value = "";
  optimizingStorage.value = true;
  emit("storageBusyChange", true);
  try {
    await invoke("ai_optimize_index_storage", { scanId });
    if (mounted && scanId === props.scanId) {
      storageOptimized.value = true;
    }
  } catch (cause) {
    if (mounted && scanId === props.scanId) storageError.value = String(cause);
  } finally {
    optimizingStorage.value = false;
    emit("storageBusyChange", false);
    if (mounted) current.refresh();
  }
}

watch(() => props.scanId, () => {
  issues.value = undefined;
  issuesOpen.value = false;
  issuePage.value = 0;
  indexError.value = "";
  storageOptimized.value = false;
  storageError.value = "";
  confirmOpen.value = false;
});

watch([issuesOpen, issuePage, () => index.value?.failed, indexTask], async (_, __, cleanup) => {
  const scanId = props.scanId;
  if (!issuesOpen.value || scanId === undefined) return;
  let receiving = true;
  cleanup(() => { receiving = false; });
  try {
    const value = await invoke<typeof issues.value>("ai_index_issues", { scanId, page: issuePage.value });
    if (receiving && scanId === props.scanId) issues.value = value;
  } catch (cause) { if (receiving) indexError.value = String(cause); }
});

onMounted(async () => {
  void watchInferenceStatus();
  try { catalog.value = await invoke<ModelOption[]>("ai_model_catalog", { kind: props.modelKind }); }
  catch (cause) { modelError.value = String(cause); }
});
onBeforeUnmount(() => {
  mounted = false;
  unlistenDevice?.();
});
defineExpose({ openSettings: () => { open.value = true; } });
</script>

<template>
  <section class="ai-settings" :aria-label="peopleModel ? '人物模型设置' : 'AI 搜索设置'">
    <div class="ai-summary">
      <span class="ai-label"><ElIcon aria-hidden="true"><MagicStick /></ElIcon>本地 AI</span>
      <span class="model-status" :class="{ ready: model?.activeReady }" role="status">{{ modelTask ? '正在处理模型…' : !model?.activeReady ? '尚未安装可用模型' : inference?.sessions.length ? '当前模型已加载' : '已安装，使用时加载' }}</span>
      <span v-if="displayedIndex && !showProgress" role="status">{{ peopleModel ? '已分析' : '已索引' }} {{ displayedIndex.indexed }} / {{ displayedIndex.total }} 张<span v-if="displayedIndex.pending"> · 待处理 {{ displayedIndex.pending }} 张</span><span v-if="displayedIndex.failed"> · 失败 {{ displayedIndex.failed }} 张</span></span>
      <ElButton v-if="!peopleModel && scanId !== undefined && !bothRunning" type="primary"
        :disabled="!indexes.canStartBoth()" @click="indexes.startBoth()">同时建立内容和人物索引</ElButton>
      <ElButton v-if="scanId !== undefined && model?.activeReady && !indexTask"
        :disabled="!current.canStart()" @click="current.start()">{{ singleLabel }}</ElButton>
      <ElButton v-if="bothRunning" :disabled="indexes.content.state.stopping && indexes.people.state.stopping" @click="indexes.stopBoth()">停止全部</ElButton>
      <ElButton class="settings-toggle" text :icon="Setting" :aria-expanded="open" :aria-controls="settingsId" @click="open = !open">{{ peopleModel ? '人物模型设置' : 'AI 搜索设置' }}</ElButton>
    </div>
    <div v-if="showProgress" class="index-progress">
      <AiIndexProgress v-if="indexes.showBoth || indexes.content.state.running || !peopleModel" label="内容索引" :job="indexes.content" />
      <AiIndexProgress v-if="indexes.showBoth || indexes.people.state.running || peopleModel" label="人物索引" :job="indexes.people" />
    </div>
    <div v-if="!peopleModel && scanId !== undefined" class="ai-summary index-requirements">
      <template v-if="model && !model.activeReady"><span>尚缺内容模型</span><ElButton text @click="open = true">安装内容模型</ElButton></template>
      <template v-if="indexes.people.state.model && !indexes.people.state.model.activeReady"><span>尚缺人物模型</span><ElButton text :disabled="libraryBusy" @click="emit('openPeopleModel')">安装人物模型</ElButton></template>
      <span v-if="index?.writable === false || indexes.people.state.status?.writable === false">同时建库需要两项索引均可写。</span>
      <span v-if="!indexes.showBoth && indexes.people.state.error" class="error" role="alert">{{ indexes.people.state.error }}</span>
    </div>
    <div v-show="open" :id="settingsId" class="ai-settings-body">
      <p>{{ peopleModel ? "在本机检出人脸，自动按人物分组，可命名和修改归属。" : "用中文描述寻找照片。" }}模型安装后可断网使用，照片只在本机处理。</p>
      <p>当前使用：<strong>{{ activeModel?.name ?? '正在读取…' }}</strong></p>
      <label v-if="inference?.supportsDirectml" class="model-picker">推理设备
        <select :value="inference.saved" :disabled="deviceSaving" @change="setInferencePreference">
          <option value="auto">自动（优先 GPU）</option>
          <option value="cpu">仅 CPU</option>
        </select>
      </label>
      <p v-if="inference" role="status">
        当前推理后端为 <strong>{{ deviceStatus }}</strong>。
        <span v-if="inference.saved !== inference.current">设备设置将在重启 PhotoSys 后生效。</span>
      </p>
      <p v-for="reason in fallbackReasons" :key="reason" class="description">已回退到 CPU。{{ reason }}</p>
      <p v-if="deviceError" class="error" role="alert">{{ deviceError }}</p>
      <label class="model-picker">选择模型
        <select v-model="selectedModelId" :disabled="modelTask || optimizingStorage" @change="selectModel">
          <option v-for="option in catalog" :key="option.id" :value="option.id">{{ option.name }}{{ option.id === model?.activeModelId ? '（当前使用）' : '' }}</option>
        </select>
      </label>
      <article v-if="selectedModel" class="model-description">
        <strong>{{ selectedModel.name }}</strong>
        <span class="model-badge">{{ pendingSelection ? '待选择' : '当前使用' }} · {{ modelTask ? '正在检查／处理模型…' : model?.modelId === selectedModelId && model.ready ? !pendingSelection && inference?.sessions.length ? '已安装并加载' : '已安装，使用前校验' : '尚未安装可用模型' }}</span>
        <p>{{ selectedModel.description }}</p>
        <p>下载大小：{{ formatBytes(selectedModel.assets.reduce((sum, asset) => sum + asset.size, 0)) }} · CPU：{{ selectedModel.cpu }}</p>
        <p class="description">{{ selectedModel.measurement }}</p>
        <p>许可：{{ selectedModel.license }} · <a :href="selectedModel.source" target="_blank" rel="noopener noreferrer" @click.prevent="openModelSource">模型来源与说明</a></p>
        <p>仅分析照片与实况封面，不分析视频。人物名称需要手动整理；内容搜索不提供专门的图片文字识别。</p>
      </article>
      <div class="ai-directory">
        <label :for="directoryId">模型安装目录</label>
        <input :id="directoryId" :value="model?.directory ?? ''" placeholder="请手动指定目录" readonly />
        <button class="secondary" type="button" :disabled="modelTask || indexTask || current.state.editing || optimizingStorage" @click="chooseDirectory">选择目录</button>
      </div>
      <p class="description">多个相册可以共用此目录；更换目录不会搬动或删除原有模型。</p>
      <div class="ai-summary">
        <label>下载源 <select v-model="source" :disabled="modelTask">
          <option value="mirror">国内优先 · HF-Mirror（第三方镜像）</option>
          <option value="official">Hugging Face 原源</option>
        </select></label>
        <button type="button" :disabled="!model?.directory || modelTask || optimizingStorage" @click="install(false)">
          {{ model?.resumableBytes ? '继续下载 / 重试安装' : model?.ready ? '重新下载 / 修复模型' : '下载并安装模型' }}
        </button>
        <button class="secondary" type="button" :disabled="!model?.directory || modelTask || optimizingStorage" @click="install(true)">导入离线模型包</button>
        <button v-if="pendingSelection" type="button" :disabled="modelTask || !model?.ready || optimizingStorage" @click="prepareActivation">使用此模型</button>

      </div>
      <p v-if="model?.resumableBytes && !progress">可继续下载：{{ formatBytes(model.resumableBytes) }}</p>
      <p v-if="index && !index.writable">当前相册不能写入 AI 索引，已有有效索引仍可搜索。</p>
      <p v-if="!peopleModel">首次可单独建立内容索引，也可同时建立内容和人物索引。之后打开或刷新相册会自动更新新增和变化的照片。可中途停止，下次继续。</p>
      <div v-if="index?.canOptimizeStorage || optimizingStorage" class="ai-summary">
        <ElButton :disabled="!canOptimizeStorage" :loading="optimizingStorage" @click="optimizeIndexStorage">优化搜索速度</ElButton>
        <p class="description">整理当前相册的已有索引，无需重新分析照片。</p>
      </div>
      <p class="description">选择和安装不会更换当前模型；点击“使用此模型”后才生效。可导入与所选模型匹配的 PhotoSys 离线模型包（ZIP）。</p>
      <p class="description">模型选择对所有相册统一生效。{{ switchNotice }}</p>
      <p class="description">原照片、收藏和浏览方向保留，旧模型文件保留。其他相册下次打开时分别提示重建。</p>
    </div>
    <div v-if="displayedIndex?.needsRebuild" class="rebuild-notice" role="status">
      <strong>需要重建{{ peopleModel ? '人物索引' : '内容索引' }}</strong>
      <p>{{ displayedIndex.rebuildReason }} 当前待处理 {{ displayedIndex.pending }} 张照片。</p>
      <p>{{ switchNotice }}</p>
      <p v-if="!displayedIndex.writable">此相册只读，取得写入权限后才能重建。</p>
    </div>
    <ElDialog v-model="confirmOpen" title="更换本地 AI 模型" width="min(36rem, 94vw)" :close-on-click-modal="false" :close-on-press-escape="!modelTask" :show-close="!modelTask" append-to-body>
      <p>从「{{ activeModel?.name }}」更换为「{{ selectedModel?.name }}」。</p>
      <p v-if="affectedCount !== undefined">当前相册需要重新处理 {{ affectedCount }} 张照片；已有兼容结果会复用。</p>
      <p v-else>尚未打开相册，下次打开时将检查并提示重建。</p>
      <p>{{ switchNotice }}</p>
      <p>正在运行的该类分析任务会停止。原照片、收藏、浏览方向及旧模型文件保留。模型选择对所有相册统一生效，其他相册下次打开时分别提示重建。</p>
      <p v-if="modelError" class="error" role="alert">{{ modelError }}</p>
      <template #footer><ElButton :disabled="modelTask" @click="confirmOpen = false">取消</ElButton><ElButton type="primary" :loading="modelTask" @click="activateModel">更换模型，稍后手动重建</ElButton></template>
    </ElDialog>
      <div v-if="progress" role="status">
        <p>{{ { downloading: '正在下载', verifying: '正在校验', testing: '正在加载自检', importing: '正在导入' }[progress.phase] }} · {{ progress.file }}<span v-if="progress.phase === 'downloading'"> · {{ progress.source === 'mirror' ? 'HF-Mirror' : 'Hugging Face' }}</span></p>
        <progress :value="progress.downloaded" :max="progress.total" aria-label="模型安装进度"></progress>
        <p>{{ formatBytes(progress.downloaded) }} / {{ formatBytes(progress.total) }}</p>
        <ElButton :disabled="cancelling" @click="cancelInstall">{{ cancelling ? '正在取消…' : '取消安装' }}</ElButton>
      </div>
      <p v-if="model?.message" role="status">{{ model.message }}</p>
      <p v-if="modelError" class="error" role="alert">{{ modelError }}</p>
    <p v-if="index?.message" class="error" role="alert">{{ index.message }}</p>
    <p v-if="indexError" class="error" role="alert">{{ indexError }}</p>
    <p v-if="optimizingStorage" role="status">正在优化 AI 索引，完成后可继续搜索。</p>
    <p v-else-if="storageOptimized" role="status">已优化当前相册的 AI 搜索速度。</p>
    <p v-if="storageError" class="error" role="alert">{{ storageError }}</p>
    <details v-if="index?.failed" :open="issuesOpen" @toggle="issuesOpen = ($event.target as HTMLDetailsElement).open">
      <summary>AI 索引问题（{{ index.failed }}）</summary>
      <ul v-if="issues"><li v-for="issue in issues.items" :key="issue.path">{{ issue.path }} · {{ issue.reason }}</li></ul>
      <nav v-if="issues && issues.total > 24" class="ai-summary" aria-label="AI 索引问题分页">
        <button class="secondary" type="button" :disabled="issues.page === 0" @click="issuePage--">上一页</button>
        <span>{{ issues.page + 1 }} / {{ Math.ceil(issues.total / 24) }}</span>
        <button class="secondary" type="button" :disabled="(issues.page + 1) * 24 >= issues.total" @click="issuePage++">下一页</button>
      </nav>
    </details>
  </section>
</template>

<style scoped>
.index-progress { display: grid; gap: .75rem; margin: .75rem 0; }
.index-requirements:not(:empty) { margin-top: .5rem; }
.ai-summary :deep(.el-button + .el-button) { margin-left: 0; }
.model-picker { display:flex; flex-wrap:wrap; gap:.75rem; align-items:center; }
.model-description { margin:1rem 0; padding:1rem; border:1px solid var(--control-border); border-radius:.6rem; background:var(--surface); }
.model-badge { display:block; margin-top:.4rem; color:var(--muted); }
.rebuild-notice { margin-top:1rem; padding:1rem; border:1px solid var(--warning); border-radius:.6rem; background:var(--warning-soft); color:var(--warning); }
.ai-settings { margin: 0 0 20px; padding: 8px 0; border-bottom: 1px solid var(--border); color: var(--muted); }
.ai-label { display: inline-flex; align-items: center; gap: 0.5rem; color: var(--accent); font-weight: 650; }
.model-status { color: var(--muted); }
.model-status.ready { color: var(--accent); }
.ai-settings .ai-summary > .settings-toggle { margin-left: auto; }
.ai-settings-body { color: var(--text-secondary); font-size: 0.875rem; }
.ai-directory label { margin: 0; }
.ai-directory input { box-sizing: border-box; min-height: 40px; padding: 0.5rem 0.75rem; border: 1px solid var(--control-border); border-radius: 8px; background: var(--surface); color: inherit; font: inherit; text-overflow: ellipsis; }
.ai-settings select { min-height: 40px; padding: 0.375rem; border: 1px solid var(--control-border); border-radius: 8px; background: var(--surface); color: inherit; font: inherit; }
.ai-settings-body > .ai-summary > label { display: flex; flex-wrap: wrap; align-items: center; gap: 0.5rem; margin: 0; }
@media (max-width: 48rem) { .ai-settings .ai-summary > .settings-toggle { margin-left: 0; } }
.ai-summary { display: flex; flex-wrap: wrap; align-items: center; gap: 0.6rem 1rem; }
.ai-summary span { font-size: 13px; }
.ai-settings-body { margin-top: 1rem; border-top: 1px solid var(--border); padding-top: 0.5rem; }
.ai-directory { display: flex; flex-wrap: wrap; align-items: center; gap: 0.6rem; }
.ai-directory input { flex: 1; min-width: 12rem; }
.ai-settings p { overflow-wrap: anywhere; }
.ai-settings progress { width: 100%; }
.ai-settings select { max-width: 100%; }
</style>
