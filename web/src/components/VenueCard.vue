<script setup lang="ts">
import {
  HeadphoneOff,
  Headphones,
  Mic,
  MicOff,
  VideoOff,
} from "lucide-vue-next";
import { computed, onBeforeUnmount, ref, toRef, watch } from "vue";
import { resumeSharedAudioContext, useAudioMeter } from "../composables/useAudioMeter";
import type { VenueMedia } from "../stores/conference";

const props = defineProps<{
  venue: VenueMedia;
  isActive: boolean;
  activeVenue: string;
  autoMuteReceiving: boolean;
  canControl: boolean;
  disabled?: boolean;
}>();

const emit = defineEmits<{
  (e: "select", venueId: string): void;
}>();

const videoEl = ref<HTMLVideoElement | null>(null);
const audioEl = ref<HTMLAudioElement | null>(null);
const monitoring = ref(false);

const audioMediaStreamTrack = computed(() => props.venue.audioMediaStreamTrack);
const audioMutedRef = computed(() => props.venue.audioMuted);
const { peakDb, rmsNormalized, peakNormalized } = useAudioMeter(
  toRef(() => audioMediaStreamTrack.value),
  toRef(() => audioMutedRef.value),
);

const label = computed(() =>
  props.venue.id
    .split("-")
    .map((p) => p.charAt(0).toUpperCase() + p.slice(1))
    .join(" "),
);

const isReceiving = computed(
  () => props.activeVenue !== "none" && props.activeVenue !== props.venue.id,
);

const meterSegments = 24;
function segmentColor(indexFromBottom: number): string {
  const ratio = (indexFromBottom + 1) / meterSegments;
  if (ratio > 0.85) return "bg-rose-500";
  if (ratio > 0.65) return "bg-amber-400";
  return "bg-emerald-400";
}

function isSegmentLit(indexFromBottom: number): boolean {
  const threshold = indexFromBottom / meterSegments;
  return rmsNormalized.value > threshold && !props.venue.audioMuted;
}

const peakPositionStyle = computed(() => {
  if (props.venue.audioMuted || peakNormalized.value <= 0.01) return null;
  const pct = Math.min(1, Math.max(0, peakNormalized.value));
  // Keep the 2px peak marker flush inside the meter container even at 0 dBFS.
  return { bottom: `calc(${(pct * 100).toFixed(2)}% - ${(pct * 2).toFixed(2)}px)` };
});

let attachedVideoTrack: VenueMedia["videoTrack"] = null;
let attachedAudioTrack: VenueMedia["audioTrack"] = null;

function detachVideo() {
  if (attachedVideoTrack && videoEl.value) {
    try {
      attachedVideoTrack.detach(videoEl.value);
    } catch {
      // ignore
    }
  }
  attachedVideoTrack = null;
}

function detachAudio() {
  if (attachedAudioTrack && audioEl.value) {
    try {
      attachedAudioTrack.detach(audioEl.value);
    } catch {
      // ignore
    }
  }
  attachedAudioTrack = null;
}

watch(
  [() => props.venue.videoTrack, videoEl],
  ([track, el]) => {
    if (track === attachedVideoTrack && el) return;
    detachVideo();
    if (track && el) {
      track.attach(el);
      attachedVideoTrack = track;
    }
  },
  { immediate: true },
);

watch(
  [() => props.venue.audioTrack, audioEl, monitoring],
  ([track, el, isMon]) => {
    if (!el) return;
    // Set muted state BEFORE attaching so track.attach() cannot produce an
    // unmuted blip or trigger an autoplay block when monitoring is off.
    el.muted = !isMon;
    if (track !== attachedAudioTrack) {
      detachAudio();
      if (track) {
        track.attach(el);
        attachedAudioTrack = track;
        // Keep the muted element playing so Chromium's WebRTC audio pipeline
        // feeds live samples to the Web Audio AnalyserNode.
        void el.play().catch(() => {});
      }
    } else if (isMon && track) {
      void el.play().catch(() => {});
    }
  },
  { immediate: true },
);

function toggleMonitor(event: Event) {
  event.stopPropagation();
  void resumeSharedAudioContext();
  monitoring.value = !monitoring.value;
}

function onCardClick() {
  if (!props.canControl || props.disabled) return;
  emit("select", props.venue.id);
}

onBeforeUnmount(() => {
  detachVideo();
  detachAudio();
});
</script>

<template>
  <div
    role="button"
    :tabindex="canControl ? 0 : -1"
    @click="onCardClick"
    @keydown.enter.self.prevent="onCardClick"
    @keydown.space.self.prevent="onCardClick"
    class="group relative flex flex-col overflow-hidden rounded-2xl border transition-all duration-150"
    :class="[
      isActive
        ? 'border-rose-500 bg-zinc-900 shadow-[0_0_0_1px_rgba(244,63,94,0.6),0_0_32px_rgba(244,63,94,0.18)]'
        : isReceiving
          ? 'border-sky-500/50 bg-zinc-900/90 hover:border-sky-400'
          : 'border-zinc-800 bg-zinc-900/90 hover:border-zinc-600',
      canControl ? 'cursor-pointer' : 'cursor-default',
    ]"
  >
    <!-- Header bar -->
    <div class="flex items-center justify-between border-b border-zinc-800 px-4 py-3">
      <div class="flex items-center gap-2.5">
        <span
          class="h-2.5 w-2.5 rounded-full"
          :class="venue.connected ? 'bg-emerald-400 shadow-[0_0_8px_rgba(52,211,153,0.7)]' : 'bg-zinc-600'"
        />
        <span class="text-sm font-semibold tracking-tight text-zinc-100">{{ label }}</span>
        <span class="rounded bg-zinc-800 px-1.5 py-0.5 font-mono text-[10px] text-zinc-400">
          {{ venue.id }}
        </span>
      </div>

      <div class="flex items-center gap-2">
        <span
          v-if="isActive"
          class="inline-flex items-center gap-1.5 rounded-full bg-rose-500 px-2.5 py-0.5 text-[11px] font-bold uppercase tracking-wider text-white"
        >
          <span class="h-1.5 w-1.5 animate-pulse rounded-full bg-white" />
          On Air
        </span>
        <span
          v-else-if="isReceiving"
          class="inline-flex items-center rounded-full border border-sky-500/40 bg-sky-500/15 px-2.5 py-0.5 text-[11px] font-semibold uppercase tracking-wider text-sky-300"
        >
          Receiving
        </span>
        <span
          v-else
          class="inline-flex items-center rounded-full border border-zinc-700 bg-zinc-800 px-2.5 py-0.5 text-[11px] font-medium uppercase tracking-wider text-zinc-400"
        >
          Standby
        </span>

        <span
          v-if="venue.connected && venue.audioMuted"
          class="inline-flex items-center gap-1 rounded-full border border-amber-500/40 bg-amber-500/15 px-2 py-0.5 text-[11px] font-semibold text-amber-300"
          title="Microphone muted"
        >
          <MicOff class="h-3 w-3" />
          {{ isReceiving && autoMuteReceiving ? "Auto-muted" : "Muted" }}
        </span>
        <span
          v-else-if="venue.connected"
          class="inline-flex items-center gap-1 rounded-full border border-emerald-500/30 bg-emerald-500/10 px-2 py-0.5 text-[11px] font-medium text-emerald-300"
        >
          <Mic class="h-3 w-3" />
          Live
        </span>
      </div>
    </div>

    <!-- Video preview + Vertical VU meter -->
    <div class="flex flex-1 gap-3 p-3">
      <div
        class="relative flex aspect-video flex-1 items-center justify-center overflow-hidden rounded-xl bg-black ring-1 ring-zinc-800"
      >
        <video
          v-show="venue.connected && venue.videoTrack"
          ref="videoEl"
          autoplay
          playsinline
          muted
          class="h-full w-full object-contain"
        />
        <div
          v-if="!venue.connected || !venue.videoTrack"
          class="flex flex-col items-center gap-2 text-zinc-500"
        >
          <VideoOff class="h-8 w-8" />
          <span class="text-xs font-medium uppercase tracking-wider">
            {{ venue.connected ? "No Video Track" : "Offline" }}
          </span>
        </div>

        <!-- Low-res preview tag -->
        <span
          v-if="venue.connected && venue.videoTrack"
          class="absolute bottom-2 left-2 rounded bg-black/65 px-1.5 py-0.5 font-mono text-[10px] text-zinc-300 backdrop-blur"
        >
          LOW SIMULCAST
        </span>

        <!-- Private Cue / Monitor toggle -->
        <button
          type="button"
          @click="toggleMonitor"
          @keydown.enter.stop
          @keydown.space.stop
          :title="monitoring ? 'Mute local cue monitor' : 'Listen via local cue monitor'"
          class="absolute bottom-2 right-2 inline-flex items-center gap-1.5 rounded-lg border px-2.5 py-1 text-xs font-medium backdrop-blur transition"
          :class="
            monitoring
              ? 'border-emerald-400/60 bg-emerald-500/25 text-emerald-200'
              : 'border-zinc-700 bg-black/65 text-zinc-300 hover:border-zinc-500 hover:text-white'
          "
        >
          <Headphones v-if="monitoring" class="h-3.5 w-3.5" />
          <HeadphoneOff v-else class="h-3.5 w-3.5" />
          {{ monitoring ? "Cue On" : "Cue Off" }}
        </button>

        <audio ref="audioEl" autoplay muted class="hidden" />
      </div>

      <!-- Vertical dBFS VU meter -->
      <div class="flex w-8 flex-col items-center justify-between gap-1 py-0.5">
        <div
          class="relative flex w-4 flex-1 flex-col-reverse gap-[2px] overflow-hidden rounded bg-zinc-950 p-[2px] ring-1 ring-zinc-800"
        >
          <div
            v-for="n in meterSegments"
            :key="n"
            class="flex-1 rounded-[1px] transition-opacity duration-75"
            :class="[
              segmentColor(n - 1),
              isSegmentLit(n - 1) ? 'opacity-100' : 'opacity-15',
            ]"
          />
          <div
            v-if="peakPositionStyle"
            class="pointer-events-none absolute inset-x-[2px] h-[2px] bg-white shadow-[0_0_4px_rgba(255,255,255,0.85)]"
            :style="peakPositionStyle"
          />
        </div>
        <span class="tabular-nums font-mono text-[9px] text-zinc-400">
          {{ venue.audioMuted || peakDb <= -59 ? "-∞" : `${Math.round(peakDb)}` }}
        </span>
      </div>
    </div>

    <!-- Footer hint -->
    <div
      class="flex items-center justify-between border-t border-zinc-800/80 px-4 py-2 text-[11px] text-zinc-400"
    >
      <span>{{ venue.connected ? "Connected" : "Awaiting venue client" }}</span>
      <span v-if="canControl" class="font-medium text-zinc-300 group-hover:text-white">
        {{ isActive ? "Currently broadcasting" : "Click to route ON AIR" }}
      </span>
      <span v-else class="text-zinc-500">Read-only view</span>
    </div>
  </div>
</template>
