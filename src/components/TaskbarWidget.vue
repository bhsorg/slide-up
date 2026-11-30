<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { PhysicalPosition, PhysicalSize } from "@tauri-apps/api/dpi";
import { currentMonitor, getCurrentWindow } from "@tauri-apps/api/window";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { WebviewWindow } from "@tauri-apps/api/webviewWindow";
import {
  ChevronLeft,
  ChevronRight,
  Maximize2,
  Music2,
  Pause,
  Play,
  SkipBack,
  SkipForward,
  Volume2,
  VolumeX,
  X,
} from "@lucide/vue";
import { useLibraryStore } from "../stores/library";
import { usePlayerStore } from "../stores/player";
import { useSettingsStore } from "../stores/settings";
import { useLyrics } from "../composables/useLyrics";
import { api, events, onEvent } from "../services/tauri";

const VIDEO_WIDGET_LABEL = "video-widget";
const PLAYLIST_WIDGET_LABEL = "playlist-widget";
type DetachedWidgetLabel = typeof VIDEO_WIDGET_LABEL | typeof PLAYLIST_WIDGET_LABEL;

const library = useLibraryStore();
const player = usePlayerStore();
const settings = useSettingsStore();
const taskbarWindow = getCurrentWindow();
const {
  activeLine,
  load: loadLyrics,
  clear: clearLyrics,
  updatePosition: updateLyricPosition,
} = useLyrics();

const ready = ref(false);
const collapsed = ref(false);
const volumeSliderVisible = ref(false);
const videoWidgetOpen = ref(false);
const playlistWidgetOpen = ref(false);
const openingVideoWidget = ref(false);
const openingPlaylistWidget = ref(false);
let unlistenVideoWidget: (() => void) | null = null;
let unlistenPlaylistWidget: (() => void) | null = null;
let activeDragPointer: number | null = null;
let dragMoved = false;
let dragState: {
  pointerId: number;
  startScreenX: number;
  startScreenY: number;
  startPosition: PhysicalPosition;
  scaleFactor: number;
} | null = null;
let pendingDragPosition: PhysicalPosition | null = null;
let dragAnimationFrame = 0;

const current = computed(() => player.state.current);
const hasTrack = computed(() => !!current.value);
const isVideo = computed(() => current.value?.kind === "video");
const playing = computed(() => hasTrack.value && player.state.status === "playing");
const artwork = computed(() => library.coverUrl(current.value));
const titleText = computed(() => current.value?.title || "Nothing playing");
const subtitleText = computed(() => {
  const item = current.value;
  if (!item) return "Nothing playing";
  return [item.artist, item.album].filter(Boolean).join(" · ") || item.kind;
});
const progress = computed(() =>
  hasTrack.value && player.state.durationMs > 0
    ? (player.state.positionMs / player.state.durationMs) * 100
    : 0,
);

watch(
  () => player.state.current?.id,
  () => {
    const item = current.value;
    if (item && !isVideo.value) void loadLyrics(item);
    else clearLyrics();
  },
  { immediate: true },
);

watch(
  () => player.state.positionMs,
  (positionMs) => updateLyricPosition(positionMs),
);

const widgetOpacityStyle = computed(() => {
  if (!settings.settings.taskbarWidgetTransparent) {
    return {
      "--widget-min-opacity": "1",
      "--widget-max-opacity": "1",
    };
  }
  const minimum = Math.max(0, Math.min(100, settings.settings.playerWidgetMinOpacity));
  const maximum = Math.max(
    minimum,
    Math.max(0, Math.min(100, settings.settings.playerWidgetMaxOpacity)),
  );
  return {
    "--widget-min-opacity": String(minimum / 100),
    "--widget-max-opacity": String(maximum / 100),
  };
});

onMounted(() => {
  document.getElementById("boot-splash")?.remove();
  ready.value = true;
  void getCurrentWebview().setBackgroundColor([0, 0, 0, 0]).catch(() => {});

  void onEvent<boolean>(events.videoWidgetVisibilityChanged, (visible) => {
    videoWidgetOpen.value = visible;
    if (!visible && playlistWidgetOpen.value) {
      void positionAttachedWidgets(false, true).catch(() => {});
    }
  })
    .then((unlisten) => {
      unlistenVideoWidget = unlisten;
    })
    .catch(() => {});

  void onEvent<boolean>(events.playlistWidgetVisibilityChanged, (visible) => {
    playlistWidgetOpen.value = visible;
    if (!visible && videoWidgetOpen.value) {
      void positionAttachedWidgets(true, false).catch(() => {});
    }
  })
    .then((unlisten) => {
      unlistenPlaylistWidget = unlisten;
    })
    .catch(() => {});

  void (async () => {
    const [currentSettings] = await Promise.all([
      api.getSettings().catch(() => null),
      settings.initialize().catch(() => {}),
      player.initialize().catch(() => {}),
    ]);
    if (currentSettings && !currentSettings.taskbarWidget) {
      await taskbarWindow.hide().catch(() => {});
      return;
    }
    await taskbarWindow.show().catch(() => {});
  })();
});

onBeforeUnmount(() => {
  unlistenVideoWidget?.();
  unlistenPlaylistWidget?.();
  if (dragAnimationFrame) cancelAnimationFrame(dragAnimationFrame);
  player.dispose();
  settings.disposeListeners();
});

async function togglePlayback() {
  if (!hasTrack.value) return;
  await player.togglePause();
}

function onDragStart(event: PointerEvent) {
  if (event.button !== 0) return;
  const target = event.target as HTMLElement;
  if (target.closest(".controls, button, input, select, textarea, a, [data-no-drag]")) return;
  event.preventDefault();

  dragMoved = false;
  activeDragPointer = event.pointerId;
  void (async () => {
    const [startPosition, scaleFactor] = await Promise.all([
      taskbarWindow.outerPosition(),
      taskbarWindow.scaleFactor(),
    ]);
    if (activeDragPointer !== event.pointerId) return;
    dragState = {
      pointerId: event.pointerId,
      startScreenX: event.screenX,
      startScreenY: event.screenY,
      startPosition,
      scaleFactor,
    };
  })().catch(() => {
    activeDragPointer = null;
    dragState = null;
  });
}

function onDragMove(event: PointerEvent) {
  const state = dragState;
  if (!state || state.pointerId !== event.pointerId) return;
  const dx = event.screenX - state.startScreenX;
  const dy = event.screenY - state.startScreenY;
  if (!dragMoved && (Math.abs(dx) > 3 || Math.abs(dy) > 3)) {
    dragMoved = true;
    const root = event.currentTarget as HTMLElement | null;
    if (root && !root.hasPointerCapture(event.pointerId)) {
      try {
        root.setPointerCapture(event.pointerId);
      } catch {
        // Ignore if pointer capture is unavailable.
      }
    }
  }
  pendingDragPosition = new PhysicalPosition(
    Math.round(state.startPosition.x + dx * state.scaleFactor),
    Math.round(state.startPosition.y + dy * state.scaleFactor),
  );
  if (dragAnimationFrame) return;
  dragAnimationFrame = requestAnimationFrame(() => {
    dragAnimationFrame = 0;
    const position = pendingDragPosition;
    if (!position) return;
    void taskbarWindow.setPosition(position).catch(() => {});
  });
}

function onDragEnd(event: PointerEvent) {
  if (activeDragPointer !== event.pointerId) return;
  activeDragPointer = null;
  dragState = null;
  const target = event.currentTarget as HTMLElement | null;
  if (target?.hasPointerCapture(event.pointerId)) {
    try {
      target.releasePointerCapture(event.pointerId);
    } catch {
      // Ignore if capture was already released.
    }
  }
  if (dragAnimationFrame) {
    cancelAnimationFrame(dragAnimationFrame);
    dragAnimationFrame = 0;
  }
  const position = pendingDragPosition;
  pendingDragPosition = null;
  if (position && dragMoved) {
    void taskbarWindow
      .setPosition(position)
      .then(() => {
        if (videoWidgetOpen.value || playlistWidgetOpen.value) {
          return positionAttachedWidgets(videoWidgetOpen.value, playlistWidgetOpen.value);
        }
      })
      .catch(() => {});
    void settings.patch({ taskbarWidgetX: position.x, taskbarWidgetY: position.y }).catch(() => {});
  }
}

function createWidgetWindow(
  label: DetachedWidgetLabel,
  title: string,
  width: number,
  height: number,
): Promise<WebviewWindow> {
  return new Promise((resolve, reject) => {
    const child = new WebviewWindow(label, {
      url: "index.html?widget=1",
      title,
      width,
      height,
      minWidth: 220,
      minHeight: 180,
      center: true,
      decorations: false,
      transparent: true,
      shadow: false,
      alwaysOnTop: true,
      skipTaskbar: true,
      resizable: true,
      visible: false,
      focus: false,
    });
    void child.once("tauri://created", () => resolve(child)).catch(reject);
    void child.once("tauri://error", (event) => reject(new Error(String(event.payload)))).catch(reject);
  });
}

async function getWidgetWindow(
  label: DetachedWidgetLabel,
  title: string,
  width: number,
  height: number,
): Promise<WebviewWindow> {
  const existing = await WebviewWindow.getByLabel(label);
  return existing ?? (await createWidgetWindow(label, title, width, height));
}

async function positionAttachedWidgets(showVideo: boolean, showPlaylist: boolean) {
  const [taskbarPos, taskbarSize, monitor, videoWindow, playlistWindow] = await Promise.all([
    taskbarWindow.outerPosition(),
    taskbarWindow.outerSize(),
    currentMonitor(),
    showVideo ? WebviewWindow.getByLabel(VIDEO_WIDGET_LABEL) : Promise.resolve(null),
    showPlaylist ? WebviewWindow.getByLabel(PLAYLIST_WIDGET_LABEL) : Promise.resolve(null),
  ]);
  if (!monitor) return;

  const scale = monitor.scaleFactor;
  const gap = Math.round(6 * scale);
  const targetWidth = taskbarSize.width;
  const area = monitor.workArea;
  const clamp = (value: number, min: number, max: number) =>
    Math.min(Math.max(value, min), Math.max(min, max));
  const x = clamp(taskbarPos.x, area.position.x, area.position.x + area.size.width - targetWidth);

  let bottomAnchorY = taskbarPos.y;

  if (showVideo && videoWindow) {
    const videoSize = await videoWindow.outerSize();
    const videoHeight = Math.max(Math.round(180 * scale), videoSize.height);
    if (videoSize.width !== targetWidth || videoSize.height !== videoHeight) {
      await videoWindow.setSize(new PhysicalSize(targetWidth, videoHeight));
    }
    const videoY = Math.max(area.position.y + gap, bottomAnchorY - videoHeight - gap);
    await videoWindow.setPosition(new PhysicalPosition(x, videoY));
    bottomAnchorY = videoY;
  }

  if (showPlaylist && playlistWindow) {
    const playlistSize = await playlistWindow.outerSize();
    const maxAvail = Math.max(Math.round(200 * scale), bottomAnchorY - area.position.y - gap * 2);
    const playlistHeight = Math.min(Math.max(Math.round(200 * scale), playlistSize.height), maxAvail);
    if (playlistSize.width !== targetWidth || playlistSize.height !== playlistHeight) {
      await playlistWindow.setSize(new PhysicalSize(targetWidth, playlistHeight));
    }
    const playlistY = Math.max(area.position.y + gap, bottomAnchorY - playlistHeight - gap);
    await playlistWindow.setPosition(new PhysicalPosition(x, playlistY));
  }
}

async function toggleVideoWidget() {
  if (dragMoved || openingVideoWidget.value) return;
  openingVideoWidget.value = true;
  try {
    const child = await WebviewWindow.getByLabel(VIDEO_WIDGET_LABEL);
    if (videoWidgetOpen.value) {
      await api.setWidgetVideo(false);
      await child?.hide();
      videoWidgetOpen.value = false;
      if (playlistWidgetOpen.value) {
        await positionAttachedWidgets(false, true);
      }
      return;
    }
    const videoWindow = await getWidgetWindow(VIDEO_WIDGET_LABEL, "Slide Up Video", 290, 210);
    await positionAttachedWidgets(true, playlistWidgetOpen.value);
    await videoWindow.show();
    await api.setWidgetVideo(true);
    videoWidgetOpen.value = true;
  } finally {
    openingVideoWidget.value = false;
  }
}

async function togglePlaylistWidget() {
  if (dragMoved || openingPlaylistWidget.value) return;
  openingPlaylistWidget.value = true;
  try {
    if (playlistWidgetOpen.value) {
      const child = await WebviewWindow.getByLabel(PLAYLIST_WIDGET_LABEL);
      await child?.hide();
      playlistWidgetOpen.value = false;
      if (videoWidgetOpen.value) {
        await positionAttachedWidgets(true, false);
      }
      return;
    }
    const playlistWindow = await getWidgetWindow(PLAYLIST_WIDGET_LABEL, "Slide Up Playlist", 290, 360);
    await positionAttachedWidgets(videoWidgetOpen.value, true);
    await playlistWindow.show();
    playlistWidgetOpen.value = true;
  } finally {
    openingPlaylistWidget.value = false;
  }
}

function onVolumeWheel(event: WheelEvent) {
  const delta = event.deltaY > 0 ? -0.05 : 0.05;
  void player.setVolume(player.state.volume + delta);
}

function toggleVolumeSlider() {
  volumeSliderVisible.value = !volumeSliderVisible.value;
}

async function toggleCollapse() {
  const nextCollapsed = !collapsed.value;
  collapsed.value = nextCollapsed;
  if (nextCollapsed) {
    volumeSliderVisible.value = false;
  }
  try {
    const [pos, size, scale] = await Promise.all([
      taskbarWindow.outerPosition(),
      taskbarWindow.outerSize(),
      taskbarWindow.scaleFactor(),
    ]);
    const rightEdge = pos.x + size.width;
    const targetWidth = Math.round((nextCollapsed ? 186 : 290) * scale);
    const nextX = Math.max(0, rightEdge - targetWidth);
    await taskbarWindow.setSize(new PhysicalSize(targetWidth, size.height));
    await taskbarWindow.setPosition(new PhysicalPosition(nextX, pos.y));
  } catch {
    // Keep UI state even if window resize is unavailable.
  }
}

function onSeek(event: Event) {
  const value = Number((event.target as HTMLInputElement).value);
  void player.seek(value);
}

async function restoreToPlayerWidget() {
  try {
    videoWidgetOpen.value = false;
    playlistWidgetOpen.value = false;
    const currentSettings = await api.getSettings();
    await api.updateSettings({
      ...currentSettings,
      taskbarWidget: false,
      playerWidget: true,
    });
  } finally {
    await Promise.allSettled([
      api.setWidgetVideo(false),
      WebviewWindow.getByLabel(VIDEO_WIDGET_LABEL).then((w) => w?.hide()),
      WebviewWindow.getByLabel(PLAYLIST_WIDGET_LABEL).then((w) => w?.hide()),
      taskbarWindow.hide(),
    ]);
  }
}

async function closeWidget() {
  try {
    videoWidgetOpen.value = false;
    playlistWidgetOpen.value = false;
    const currentSettings = await api.getSettings();
    if (currentSettings.taskbarWidget) {
      await api.updateSettings({ ...currentSettings, taskbarWidget: false });
    }
  } finally {
    await Promise.allSettled([
      api.setWidgetVideo(false),
      WebviewWindow.getByLabel(VIDEO_WIDGET_LABEL).then((w) => w?.hide()),
      WebviewWindow.getByLabel(PLAYLIST_WIDGET_LABEL).then((w) => w?.hide()),
      taskbarWindow.hide(),
    ]);
  }
}
</script>

<template>
  <div
    class="taskbar-widget"
    :class="{ 'is-ready': ready }"
    :style="widgetOpacityStyle"
    @pointerdown="onDragStart"
    @pointermove="onDragMove"
    @pointerup="onDragEnd"
    @pointercancel="onDragEnd"
  >
    <div class="taskbar-panel">
      <input
        class="top-seek"
        type="range"
        min="0"
        :max="Math.max(player.state.durationMs, 1)"
        :value="hasTrack ? player.state.positionMs : 0"
        :style="{ '--fill': `${progress}%` }"
        :disabled="!hasTrack"
        aria-label="Seek"
        @change="onSeek"
      />
      <div class="track-button">
        <button
          class="art"
          :class="{ placeholder: !artwork, active: videoWidgetOpen }"
          type="button"
          :title="videoWidgetOpen ? 'Hide video window' : 'Show video window'"
          @click.stop="toggleVideoWidget"
        >
          <img v-if="artwork" :src="artwork" alt="" draggable="false" />
          <Music2 v-else :size="15" />
        </button>
        <div
          class="meta"
          role="button"
          tabindex="0"
          :title="playlistWidgetOpen ? 'Hide playlist window' : 'Show playlist window'"
          @click.stop="togglePlaylistWidget"
          @keydown.enter.space.prevent="togglePlaylistWidget"
        >
          <div class="title" :title="titleText">{{ titleText }}</div>
          <div v-if="!isVideo && activeLine?.text" class="subtitle lyric" :title="activeLine.text">
            ♪ {{ activeLine.text }}
          </div>
          <div v-else class="subtitle" :title="subtitleText">{{ subtitleText }}</div>
        </div>
      </div>

      <div class="controls">
        <button
          v-if="!collapsed"
          class="icon-button"
          type="button"
          title="Previous"
          :disabled="!hasTrack"
          @click="player.previous()"
        >
          <SkipBack :size="13" fill="currentColor" />
        </button>
        <button
          class="play-button"
          type="button"
          :title="playing ? 'Pause' : 'Play'"
          :disabled="!hasTrack"
          @click="togglePlayback"
        >
          <Pause v-if="playing" :size="13" fill="currentColor" />
          <Play v-else :size="13" fill="currentColor" />
        </button>
        <button
          v-if="!collapsed"
          class="icon-button"
          type="button"
          title="Next"
          :disabled="!hasTrack"
          @click="player.next()"
        >
          <SkipForward :size="13" fill="currentColor" />
        </button>
        <button
          v-if="!collapsed"
          class="icon-button"
          :class="{ active: volumeSliderVisible }"
          type="button"
          :title="volumeSliderVisible ? 'Hide volume slider' : 'Show volume slider'"
          aria-controls="taskbar-volume-slider"
          :aria-expanded="volumeSliderVisible"
          @click="toggleVolumeSlider"
          @wheel.prevent="onVolumeWheel"
        >
          <VolumeX v-if="player.state.muted || player.state.volume === 0" :size="13" />
          <Volume2 v-else :size="13" />
        </button>
        <input
          v-if="!collapsed && volumeSliderVisible"
          id="taskbar-volume-slider"
          class="volume-slider"
          type="range"
          min="0"
          max="1"
          step="0.01"
          :value="player.state.muted ? 0 : player.state.volume"
          :style="{ '--fill': `${(player.state.muted ? 0 : player.state.volume) * 100}%` }"
          aria-label="Volume"
          title="Volume"
          @input="player.setVolume(Number(($event.target as HTMLInputElement).value))"
          @wheel.prevent="onVolumeWheel"
        />
        <button
          v-if="!collapsed && volumeSliderVisible"
          class="icon-button"
          type="button"
          :title="player.state.muted ? 'Unmute' : 'Mute'"
          @click="player.toggleMute()"
        >
          <VolumeX v-if="player.state.muted || player.state.volume === 0" :size="12" />
          <Volume2 v-else :size="12" />
        </button>
        <button
          v-if="!collapsed"
          class="icon-button"
          type="button"
          title="Restore player widget"
          @click="restoreToPlayerWidget"
        >
          <Maximize2 :size="13" />
        </button>
        <button
          class="icon-button"
          type="button"
          :title="collapsed ? 'Expand controls' : 'Collapse controls'"
          :aria-expanded="!collapsed"
          @click="toggleCollapse"
        >
          <ChevronLeft v-if="collapsed" :size="13" />
          <ChevronRight v-else :size="13" />
        </button>
        <button
          class="icon-button close-button"
          type="button"
          title="Hide taskbar audio widget"
          @click="closeWidget"
        >
          <X :size="13" />
        </button>
      </div>
    </div>
  </div>
</template>

<style scoped>
:global(html),
:global(body),
:global(#app) {
  width: 100%;
  height: 100%;
  margin: 0;
  overflow: hidden;
  background: transparent;
}

.taskbar-widget {
  box-sizing: border-box;
  width: 100%;
  height: 100%;
  padding: 2px 0;
  background: transparent;
  color: var(--text-primary);
  opacity: 0;
  user-select: none;
  touch-action: none;
  cursor: grab;
}

.taskbar-widget:active {
  cursor: grabbing;
}

.taskbar-widget.is-ready {
  opacity: var(--widget-min-opacity, 0.1);
}

.taskbar-widget.is-ready:hover {
  opacity: var(--widget-max-opacity, 1);
}

.taskbar-panel {
  position: relative;
  overflow: hidden;
  box-sizing: border-box;
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 6px;
  width: 100%;
  height: 100%;
  padding: 2px 6px 0;
  border: 1px solid var(--border-subtle);
  border-radius: 8px;
  background: var(--bg-panel);
}

.top-seek {
  position: absolute;
  top: 0;
  left: 0;
  right: 0;
  z-index: 2;
  width: 100%;
  height: 3px;
  margin: 0;
  appearance: none;
  background: linear-gradient(
    to right,
    var(--accent-purple) 0%,
    var(--accent-blue) var(--fill, 0%),
    var(--border-subtle) var(--fill, 0%),
    var(--border-subtle) 100%
  );
  cursor: pointer;
}

.top-seek:disabled {
  cursor: default;
  opacity: 0.45;
}

.top-seek::-webkit-slider-thumb {
  appearance: none;
  width: 8px;
  height: 8px;
  border: 0;
  border-radius: 50%;
  background: #fff;
  box-shadow: 0 0 0 1.5px var(--accent-purple);
  opacity: 0;
}

.top-seek:hover:not(:disabled)::-webkit-slider-thumb {
  opacity: 1;
}

.top-seek::-moz-range-thumb {
  width: 8px;
  height: 8px;
  border: 0;
  border-radius: 50%;
  background: #fff;
  opacity: 0;
}

.top-seek:hover:not(:disabled)::-moz-range-thumb {
  opacity: 1;
}

.track-button {
  display: flex;
  align-items: center;
  gap: 7px;
  flex: 1 1 0;
  min-width: 0;
  height: 100%;
  padding: 0;
  border: 0;
  color: inherit;
  background: transparent;
  text-align: left;
  cursor: pointer;
}

.art {
  flex: 0 0 26px;
  width: 26px;
  height: 26px;
  padding: 0;
  border: 0;
  display: grid;
  place-items: center;
  overflow: hidden;
  border-radius: 6px;
  color: var(--text-secondary);
  background: var(--accent-gradient-soft);
  cursor: pointer;
}

.art.active {
  outline: 1.5px solid var(--accent-purple);
}

.art img {
  width: 100%;
  height: 100%;
  object-fit: cover;
}

.meta {
  flex: 1 1 0;
  min-width: 0;
  cursor: pointer;
}

.title {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: 11px;
  font-weight: 600;
  line-height: 1.15;
}

.subtitle {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: var(--text-secondary);
  font-size: 9.5px;
  line-height: 1.15;
}

.subtitle.lyric {
  color: var(--accent-purple, #8b5cf6);
  font-weight: 500;
}

.controls {
  display: flex;
  flex: 0 0 auto;
  align-items: center;
  gap: 2px;
}

.icon-button {
  display: grid;
  place-items: center;
  width: 24px;
  height: 24px;
  border: 0;
  border-radius: 6px;
  color: var(--text-secondary);
  background: transparent;
  cursor: pointer;
}

.icon-button:hover:not(:disabled) {
  color: var(--text-primary);
  background: var(--bg-hover);
}

.icon-button.active {
  color: var(--accent-purple);
  background: var(--accent-gradient-soft);
}

.volume-slider {
  flex: 0 1 40px;
  width: 40px;
  min-width: 30px;
  height: 4px;
  margin: 0 2px;
  appearance: none;
  border-radius: var(--radius-full, 999px);
  background: linear-gradient(
    to right,
    var(--accent-purple) 0%,
    var(--accent-blue) var(--fill, 0%),
    var(--border-subtle) var(--fill, 0%),
    var(--border-subtle) 100%
  );
  cursor: pointer;
}

.volume-slider::-webkit-slider-thumb {
  width: 10px;
  height: 10px;
  appearance: none;
  border: 0;
  border-radius: 50%;
  background: var(--text-primary);
}

.volume-slider::-moz-range-thumb {
  width: 10px;
  height: 10px;
  border: 0;
  border-radius: 50%;
  background: var(--text-primary);
}

.icon-button:disabled,
.play-button:disabled {
  opacity: 0.4;
  cursor: default;
}

.play-button {
  display: grid;
  place-items: center;
  width: 26px;
  height: 26px;
  border: 0;
  border-radius: 50%;
  color: #fff;
  background: var(--accent-gradient);
  cursor: pointer;
}
</style>
