<script setup lang="ts">
import { onMounted } from "vue";
import DashboardView from "./components/DashboardView.vue";
import LoginView from "./components/LoginView.vue";
import { useConferenceStore } from "./stores/conference";

const store = useConferenceStore();

onMounted(() => {
  void store.checkSession();
});
</script>

<template>
  <div
    v-if="store.authLoading"
    class="flex min-h-screen items-center justify-center bg-zinc-950 text-sm text-zinc-400"
  >
    Loading control plane...
  </div>
  <DashboardView v-else-if="store.authenticated" />
  <LoginView v-else />
</template>
