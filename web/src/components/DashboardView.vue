<script setup lang="ts">
import { ConnectionState } from "livekit-client";
import { AlertTriangle, LogOut, Radio, RefreshCw, Volume2 } from "lucide-vue-next";
import { computed, defineAsyncComponent, onMounted } from "vue";
import {
  attachAutoplayResumeListeners,
  useGlobalAudioState,
} from "../composables/useAudioMeter";
import { useConferenceStore } from "../stores/conference";
import ControlBar from "./ControlBar.vue";
import VenueCard from "./VenueCard.vue";

const isDev = import.meta.env.DEV;
const DevVirtualVenuesPanel = isDev
  ? defineAsyncComponent(() => import("./DevVirtualVenuesPanel.vue"))
  : null;

const store = useConferenceStore();
const { isAudioSuspended, resumeSharedAudioContext } = useGlobalAudioState();

const isConnected = computed(
  () => store.connectionState === ConnectionState.Connected,
);

onMounted(() => {
  attachAutoplayResumeListeners();
});

function handleSelectVenue(venueId: string) {
  if (!store.isOrchestrator) return;
  void store.updateRoute({ activeVenue: venueId });
}
</script>

<template>
  <div class="flex min-h-screen flex-col bg-zinc-950 text-zinc-100">
    <!-- Autoplay resume banner -->
    <div
      v-if="isAudioSuspended"
      @click="resumeSharedAudioContext"
      class="flex cursor-pointer items-center justify-center gap-2 bg-amber-500/20 px-4 py-2 text-xs font-medium text-amber-200 ring-1 ring-inset ring-amber-500/30 transition hover:bg-amber-500/30"
    >
      <Volume2 class="h-4 w-4" />
      Click anywhere to enable audio meters
    </div>

    <!-- Reconnecting banner -->
    <div
      v-if="store.reconnecting"
      class="flex items-center justify-center gap-2 bg-sky-500/20 px-4 py-2 text-xs font-medium text-sky-200 ring-1 ring-inset ring-sky-500/30"
    >
      <RefreshCw class="h-3.5 w-3.5 animate-spin" />
      Reconnecting to LiveKit SFU
      <span v-if="store.reconnectAttempt > 0">
        (attempt {{ store.reconnectAttempt }})
      </span>
      ...
    </div>

    <!-- Top header -->
    <header
      class="flex flex-wrap items-center justify-between gap-3 border-b border-zinc-800 bg-zinc-900/70 px-6 py-3.5 backdrop-blur"
    >
      <div class="flex items-center gap-3">
        <div
          class="flex h-9 w-9 items-center justify-center rounded-xl bg-rose-500/15 text-rose-400 ring-1 ring-rose-500/30"
        >
          <Radio class="h-4 w-4" />
        </div>
        <div>
          <h1 class="text-sm font-semibold tracking-tight text-zinc-100">
            Conf Bridge Control
          </h1>
          <p class="font-mono text-[11px] text-zinc-400">
            {{ store.identity || "connecting..." }}
          </p>
        </div>
      </div>

      <div class="flex items-center gap-2.5">
        <span
          class="inline-flex items-center gap-1.5 rounded-full border px-2.5 py-1 text-[11px] font-semibold uppercase tracking-wider"
          :class="
            store.isOrchestrator
              ? 'border-rose-500/40 bg-rose-500/15 text-rose-300'
              : 'border-zinc-700 bg-zinc-800 text-zinc-300'
          "
        >
          {{ store.role }}
        </span>

        <span
          class="inline-flex items-center gap-1.5 rounded-full border px-2.5 py-1 text-[11px] font-medium"
          :class="
            isConnected
              ? 'border-emerald-500/30 bg-emerald-500/10 text-emerald-300'
              : 'border-amber-500/30 bg-amber-500/10 text-amber-300'
          "
        >
          <span
            class="h-1.5 w-1.5 rounded-full"
            :class="isConnected ? 'bg-emerald-400' : 'bg-amber-400 animate-pulse'"
          />
          {{ isConnected ? "Connected" : store.connectionState }}
        </span>

        <button
          type="button"
          @click="store.logout()"
          class="inline-flex items-center gap-1.5 rounded-lg border border-zinc-700 bg-zinc-800 px-3 py-1.5 text-xs font-medium text-zinc-200 transition hover:border-zinc-600 hover:bg-zinc-700"
        >
          <LogOut class="h-3.5 w-3.5" />
          Sign Out
        </button>
      </div>
    </header>

    <!-- Main workspace -->
    <main class="mx-auto flex w-full max-w-7xl flex-1 flex-col gap-5 p-6">
      <div
        v-if="store.controlError"
        class="flex items-center gap-2 rounded-xl border border-rose-500/30 bg-rose-500/10 px-4 py-2.5 text-xs text-rose-200"
      >
        <AlertTriangle class="h-4 w-4 shrink-0" />
        {{ store.controlError }}
      </div>

      <div
        class="grid gap-5"
        :class="
          store.venueList.length <= 2
            ? 'grid-cols-1 lg:grid-cols-2'
            : 'grid-cols-1 md:grid-cols-2 xl:grid-cols-3'
        "
      >
        <VenueCard
          v-for="venue in store.venueList"
          :key="venue.id"
          :venue="venue"
          :is-active="store.routingState.activeVenue === venue.id"
          :active-venue="store.routingState.activeVenue"
          :auto-mute-receiving="store.routingState.autoMuteReceivingVenue"
          :can-control="store.isOrchestrator"
          :disabled="store.isUpdatingRoute"
          @select="handleSelectVenue"
        />
      </div>

      <ControlBar />

      <component :is="DevVirtualVenuesPanel" v-if="isDev && DevVirtualVenuesPanel" />
    </main>
  </div>
</template>
