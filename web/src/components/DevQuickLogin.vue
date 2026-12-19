<script setup lang="ts">
defineProps<{
  submitting: boolean;
}>();

const emit = defineEmits<{
  (e: "quick-login", password: string): void;
}>();
</script>

<template>
  <div class="mt-5 border-t border-zinc-800 pt-4">
    <p
      class="mb-2 text-center font-mono text-[10px] uppercase tracking-wider text-amber-400/90"
    >
      Dev Quick Sign-In
    </p>
    <div class="grid grid-cols-2 gap-2">
      <button
        type="button"
        :disabled="submitting"
        @click="emit('quick-login', 'admin')"
        class="rounded-lg border border-zinc-700 bg-zinc-800/80 px-3 py-2 text-xs font-medium text-zinc-200 transition hover:border-rose-500/50 hover:text-white disabled:opacity-50"
      >
        Orchestrator
      </button>
      <button
        type="button"
        :disabled="submitting"
        @click="emit('quick-login', 'view')"
        class="rounded-lg border border-zinc-700 bg-zinc-800/80 px-3 py-2 text-xs font-medium text-zinc-200 transition hover:border-zinc-500 hover:text-white disabled:opacity-50"
      >
        Viewer
      </button>
    </div>
  </div>
</template>
