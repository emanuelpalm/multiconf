<script setup lang="ts">
import {
  ChevronDown,
  ChevronUp,
  FlaskConical,
  Mic,
  MicOff,
  Play,
  Square,
  Video,
  VideoOff,
  Zap,
} from "lucide-vue-next";
import { ref, toRef } from "vue";
import {
  useVirtualVenues,
  type VirtualAudioMode,
  type VirtualVenueView,
} from "../dev/useVirtualVenues";
import { useConferenceStore } from "../stores/conference";

const store = useConferenceStore();
const expanded = ref(false);

const {
  venueList,
  activeCount,
  busyAll,
  startVenue,
  stopVenue,
  startAll,
  stopAll,
  setAudioMode,
  toggleManualMute,
  toggleVideo,
  triggerAudioBurst,
} = useVirtualVenues(toRef(() => store.venues));

const audioModes: Array<{ value: VirtualAudioMode; label: string }> = [
  { value: "pulse", label: "Pulse" },
  { value: "tone", label: "Tone" },
  { value: "silent", label: "Silent" },
];

function formatLabel(id: string): string {
  return id
    .split("-")
    .map((p) => p.charAt(0).toUpperCase() + p.slice(1))
    .join(" ");
}

function isRunning(v: VirtualVenueView): boolean {
  return v.status === "connected" || v.status === "connecting";
}

function statusDotClass(v: VirtualVenueView): string {
  if (v.status === "connected") return "bg-emerald-400 shadow-[0_0_8px_rgba(52,211,153,0.7)]";
  if (v.status === "connecting") return "bg-amber-400 animate-pulse";
  if (v.status === "error") return "bg-rose-400";
  return "bg-zinc-600";
}
</script>

<template>
  <section
    class="overflow-hidden rounded-2xl border border-amber-500/30 bg-zinc-900/90"
  >
    <!-- Collapsible header -->
    <div
      class="flex flex-wrap items-center justify-between gap-3 px-5 py-3"
      :class="expanded ? 'border-b border-zinc-800' : ''"
    >
      <button
        type="button"
        @click="expanded = !expanded"
        class="flex items-center gap-2.5 text-left"
      >
        <span
          class="inline-flex h-7 w-7 items-center justify-center rounded-lg bg-amber-500/15 text-amber-300 ring-1 ring-amber-500/30"
        >
          <FlaskConical class="h-3.5 w-3.5" />
        </span>
        <div>
          <div class="flex items-center gap-2">
            <span class="text-xs font-semibold tracking-tight text-zinc-100">
              Virtual Venues
            </span>
            <span
              class="rounded bg-amber-500/15 px-1.5 py-0.5 font-mono text-[10px] font-semibold uppercase text-amber-300 ring-1 ring-amber-500/30"
            >
              Dev Only
            </span>
            <span class="font-mono text-[11px] text-zinc-400">
              {{ activeCount }}/{{ venueList.length }} running
            </span>
          </div>
          <p class="text-[11px] text-zinc-400">
            In-browser WebRTC publishers with synthetic 720p bars, modulated audio, and EchoGuard auto-mute
          </p>
        </div>
      </button>

      <div class="flex items-center gap-2">
        <button
          type="button"
          :disabled="busyAll || activeCount === venueList.length"
          @click="startAll"
          class="inline-flex items-center gap-1.5 rounded-lg border border-emerald-500/40 bg-emerald-500/15 px-3 py-1.5 text-xs font-medium text-emerald-200 transition hover:bg-emerald-500/25 disabled:cursor-not-allowed disabled:opacity-45"
        >
          <Play class="h-3 w-3 fill-current" />
          Start All
        </button>
        <button
          type="button"
          :disabled="busyAll || activeCount === 0"
          @click="stopAll"
          class="inline-flex items-center gap-1.5 rounded-lg border border-zinc-700 bg-zinc-800 px-3 py-1.5 text-xs font-medium text-zinc-200 transition hover:border-zinc-600 hover:bg-zinc-700 disabled:cursor-not-allowed disabled:opacity-45"
        >
          <Square class="h-3 w-3 fill-current" />
          Stop All
        </button>
        <button
          type="button"
          @click="expanded = !expanded"
          class="inline-flex items-center justify-center rounded-lg border border-zinc-700 bg-zinc-800 p-1.5 text-zinc-300 transition hover:border-zinc-600 hover:text-white"
          :aria-label="expanded ? 'Collapse virtual venues' : 'Expand virtual venues'"
        >
          <ChevronUp v-if="expanded" class="h-4 w-4" />
          <ChevronDown v-else class="h-4 w-4" />
        </button>
      </div>
    </div>

    <!-- Per-venue controls -->
    <div v-if="expanded" class="divide-y divide-zinc-800/80">
      <div
        v-for="v in venueList"
        :key="v.id"
        class="flex flex-wrap items-center justify-between gap-3 px-5 py-3"
      >
        <div class="flex items-center gap-2.5">
          <span class="h-2.5 w-2.5 rounded-full" :class="statusDotClass(v)" />
          <div>
            <div class="flex items-center gap-2">
              <span class="text-xs font-semibold text-zinc-100">
                {{ formatLabel(v.id) }}
              </span>
              <span
                class="rounded bg-zinc-800 px-1.5 py-0.5 font-mono text-[10px] text-zinc-400"
              >
                {{ v.id }}
              </span>
              <span
                v-if="v.status === 'connected'"
                class="rounded-full px-2 py-0.5 text-[10px] font-semibold uppercase tracking-wider"
                :class="
                  v.routingStatus === 'on-air'
                    ? 'bg-rose-500/20 text-rose-300 ring-1 ring-rose-500/40'
                    : v.routingStatus === 'receiving'
                      ? 'bg-sky-500/15 text-sky-300 ring-1 ring-sky-500/30'
                      : 'bg-zinc-800 text-zinc-400'
                "
              >
                {{ v.routingStatus }}
              </span>
              <span
                v-if="v.autoMuted"
                class="rounded-full border border-amber-500/40 bg-amber-500/15 px-2 py-0.5 text-[10px] font-semibold text-amber-300"
              >
                Auto-muted
              </span>
            </div>
            <p v-if="v.error" class="mt-0.5 text-[11px] text-rose-300">
              {{ v.error }}
            </p>
          </div>
        </div>

        <div class="flex flex-wrap items-center gap-2">
          <!-- Audio pattern selector -->
          <div
            class="inline-flex overflow-hidden rounded-lg border border-zinc-700 bg-zinc-950 p-0.5 text-[11px]"
          >
            <button
              v-for="mode in audioModes"
              :key="mode.value"
              type="button"
              @click="setAudioMode(v.id, mode.value)"
              class="rounded-md px-2 py-1 font-medium transition"
              :class="
                v.audioMode === mode.value
                  ? 'bg-zinc-700 text-zinc-100'
                  : 'text-zinc-400 hover:text-zinc-200'
              "
            >
              {{ mode.label }}
            </button>
          </div>

          <!-- Peak burst test button -->
          <button
            type="button"
            :disabled="v.status !== 'connected' || v.autoMuted || v.manualMuted"
            @click="triggerAudioBurst(v.id)"
            title="Send short -5 dBFS peak burst to test VU meters"
            class="inline-flex items-center gap-1 rounded-lg border border-zinc-700 bg-zinc-800 px-2.5 py-1.5 text-xs font-medium text-zinc-200 transition hover:border-amber-500/50 hover:text-amber-200 disabled:cursor-not-allowed disabled:opacity-40"
          >
            <Zap class="h-3.5 w-3.5" />
            Peak
          </button>

          <!-- Manual mute toggle -->
          <button
            type="button"
            @click="toggleManualMute(v.id)"
            :title="v.manualMuted ? 'Unmute virtual mic' : 'Mute virtual mic'"
            class="inline-flex items-center gap-1 rounded-lg border px-2.5 py-1.5 text-xs font-medium transition"
            :class="
              v.manualMuted
                ? 'border-amber-500/40 bg-amber-500/15 text-amber-200'
                : 'border-zinc-700 bg-zinc-800 text-zinc-200 hover:border-zinc-600'
            "
          >
            <MicOff v-if="v.manualMuted" class="h-3.5 w-3.5" />
            <Mic v-else class="h-3.5 w-3.5" />
            {{ v.manualMuted ? "Muted" : "Mic" }}
          </button>

          <!-- Video toggle -->
          <button
            type="button"
            @click="toggleVideo(v.id)"
            :title="v.videoEnabled ? 'Mute virtual video' : 'Enable virtual video'"
            class="inline-flex items-center gap-1 rounded-lg border px-2.5 py-1.5 text-xs font-medium transition"
            :class="
              !v.videoEnabled
                ? 'border-amber-500/40 bg-amber-500/15 text-amber-200'
                : 'border-zinc-700 bg-zinc-800 text-zinc-200 hover:border-zinc-600'
            "
          >
            <Video v-if="v.videoEnabled" class="h-3.5 w-3.5" />
            <VideoOff v-else class="h-3.5 w-3.5" />
            Video
          </button>

          <!-- Start / Stop toggle -->
          <button
            type="button"
            @click="isRunning(v) ? stopVenue(v.id) : startVenue(v.id)"
            class="inline-flex min-w-[78px] items-center justify-center gap-1.5 rounded-lg border px-3 py-1.5 text-xs font-semibold transition"
            :class="
              isRunning(v)
                ? 'border-rose-500/40 bg-rose-500/15 text-rose-200 hover:bg-rose-500/25'
                : 'border-emerald-500/40 bg-emerald-500/15 text-emerald-200 hover:bg-emerald-500/25'
            "
          >
            <Square v-if="isRunning(v)" class="h-3 w-3 fill-current" />
            <Play v-else class="h-3 w-3 fill-current" />
            {{
              v.status === "connecting"
                ? "Joining"
                : v.status === "connected"
                  ? "Stop"
                  : "Start"
            }}
          </button>
        </div>
      </div>
    </div>
  </section>
</template>
