<script setup lang="ts">
import { Eye, MicOff, Square } from "lucide-vue-next";
import { useConferenceStore } from "../stores/conference";

const store = useConferenceStore();

function onStandby() {
  void store.updateRoute({ activeVenue: "none" });
}

function onToggleAutoMute() {
  void store.updateRoute({
    autoMuteReceivingVenue: !store.routingState.autoMuteReceivingVenue,
  });
}
</script>

<template>
  <div
    class="flex flex-wrap items-center justify-between gap-4 rounded-2xl border border-zinc-800 bg-zinc-900/90 px-5 py-3.5"
  >
    <div class="flex items-center gap-3">
      <template v-if="store.isOrchestrator">
        <button
          type="button"
          :disabled="store.isUpdatingRoute || store.routingState.activeVenue === 'none'"
          @click="onStandby"
          class="inline-flex items-center gap-2 rounded-xl border px-4 py-2 text-sm font-semibold transition disabled:cursor-not-allowed disabled:opacity-45"
          :class="
            store.routingState.activeVenue === 'none'
              ? 'border-zinc-700 bg-zinc-800 text-zinc-300'
              : 'border-rose-500/50 bg-rose-600 text-white hover:bg-rose-500'
          "
        >
          <Square class="h-3.5 w-3.5 fill-current" />
          Standby / All Black
        </button>

        <button
          type="button"
          :disabled="store.isUpdatingRoute"
          @click="onToggleAutoMute"
          class="inline-flex items-center gap-2 rounded-xl border px-3.5 py-2 text-sm font-medium transition disabled:cursor-not-allowed disabled:opacity-50"
          :class="
            store.routingState.autoMuteReceivingVenue
              ? 'border-emerald-500/40 bg-emerald-500/15 text-emerald-200 hover:bg-emerald-500/25'
              : 'border-zinc-700 bg-zinc-800 text-zinc-300 hover:border-zinc-600'
          "
        >
          <MicOff class="h-4 w-4" />
          <span>Auto-mute receiving venue:</span>
          <span class="font-bold">
            {{ store.routingState.autoMuteReceivingVenue ? "ON" : "OFF" }}
          </span>
        </button>
      </template>

      <div
        v-else
        class="inline-flex items-center gap-2 rounded-xl border border-zinc-700 bg-zinc-800/70 px-3.5 py-2 text-xs font-medium text-zinc-300"
      >
        <Eye class="h-4 w-4 text-zinc-400" />
        Read-only Viewer Mode — routing controls locked to Orchestrator
      </div>
    </div>

    <div class="flex items-center gap-3 text-xs text-zinc-400">
      <span>
        Active route:
        <strong
          class="ml-1 font-mono"
          :class="
            store.routingState.activeVenue === 'none'
              ? 'text-zinc-300'
              : 'text-rose-400'
          "
        >
          {{ store.routingState.activeVenue }}
        </strong>
      </span>
      <span class="text-zinc-700">|</span>
      <span class="font-mono text-[11px] text-zinc-500">
        {{ store.roomName }}
      </span>
    </div>
  </div>
</template>
