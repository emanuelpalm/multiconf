<script setup lang="ts">
import { Lock, Radio } from "lucide-vue-next";
import { defineAsyncComponent, ref } from "vue";
import { useConferenceStore } from "../stores/conference";

const DevQuickLogin = import.meta.env.DEV
  ? defineAsyncComponent(() => import("./DevQuickLogin.vue"))
  : null;
const store = useConferenceStore();
const password = ref("");
const submitting = ref(false);

async function submitPassword(pw: string) {
  if (!pw || submitting.value) return;
  submitting.value = true;
  try {
    const ok = await store.login(pw);
    if (!ok) {
      password.value = "";
    }
  } finally {
    submitting.value = false;
  }
}

async function onSubmit() {
  await submitPassword(password.value);
}
</script>

<template>
  <div class="flex min-h-screen items-center justify-center bg-zinc-950 p-6">
    <div
      class="w-full max-w-sm rounded-2xl border border-zinc-800 bg-zinc-900/90 p-7 shadow-2xl"
    >
      <div class="mb-6 flex items-center gap-3">
        <div
          class="flex h-10 w-10 items-center justify-center rounded-xl bg-rose-500/15 text-rose-400 ring-1 ring-rose-500/30"
        >
          <Radio class="h-5 w-5" />
        </div>
        <div>
          <h1 class="text-lg font-semibold tracking-tight text-zinc-100">
            Conf Bridge
          </h1>
          <p class="text-xs text-zinc-400">Dual-Venue AV Control Plane</p>
        </div>
      </div>

      <form class="space-y-4" @submit.prevent="onSubmit">
        <div>
          <label
            for="password"
            class="mb-1.5 block text-xs font-medium uppercase tracking-wider text-zinc-400"
          >
            Access Password
          </label>
          <div class="relative">
            <Lock
              class="pointer-events-none absolute left-3 top-1/2 h-4 w-4 -translate-y-1/2 text-zinc-500"
            />
            <input
              id="password"
              v-model="password"
              type="password"
              autocomplete="current-password"
              placeholder="Orchestrator or viewer password"
              class="w-full rounded-lg border border-zinc-700 bg-zinc-950 py-2.5 pl-9 pr-3 text-sm text-zinc-100 placeholder-zinc-500 outline-none transition focus:border-rose-500 focus:ring-2 focus:ring-rose-500/20"
              autofocus
            />
          </div>
        </div>

        <p
          v-if="store.loginError"
          class="rounded-lg border border-rose-500/30 bg-rose-500/10 px-3 py-2 text-xs text-rose-300"
        >
          {{ store.loginError }}
        </p>

        <button
          type="submit"
          :disabled="submitting || !password"
          class="w-full rounded-lg bg-rose-600 px-4 py-2.5 text-sm font-medium text-white transition hover:bg-rose-500 disabled:cursor-not-allowed disabled:opacity-50"
        >
          {{ submitting ? "Signing in..." : "Sign In" }}
        </button>
      </form>

      <component
        :is="DevQuickLogin"
        v-if="DevQuickLogin"
        :submitting="submitting"
        @quick-login="submitPassword"
      />
    </div>
  </div>
</template>
