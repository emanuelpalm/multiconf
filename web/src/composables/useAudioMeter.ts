import { onBeforeUnmount, ref, watch, type Ref } from "vue";

// Shared singleton AudioContext so all venue meters stay synchronized and
// a single user gesture resumes all meters together.
let sharedAudioContext: AudioContext | null = null;
const isAudioSuspended = ref(false);
let gestureHandler: (() => void) | null = null;

function detachAutoplayResumeListeners(): void {
  if (!gestureHandler || typeof window === "undefined") return;
  window.removeEventListener("pointerdown", gestureHandler);
  window.removeEventListener("keydown", gestureHandler);
  gestureHandler = null;
}

export function getSharedAudioContext(): AudioContext | null {
  if (typeof window === "undefined") return null;
  if (!sharedAudioContext) {
    const AudioCtx =
      window.AudioContext ||
      (window as unknown as { webkitAudioContext: typeof AudioContext }).webkitAudioContext;
    if (!AudioCtx) return null;
    sharedAudioContext = new AudioCtx();
    isAudioSuspended.value = sharedAudioContext.state === "suspended";
    sharedAudioContext.addEventListener("statechange", () => {
      if (!sharedAudioContext) return;
      const suspended = sharedAudioContext.state === "suspended";
      isAudioSuspended.value = suspended;
      if (!suspended) {
        detachAutoplayResumeListeners();
      } else {
        attachAutoplayResumeListeners();
      }
    });
  }
  return sharedAudioContext;
}

export async function resumeSharedAudioContext(): Promise<void> {
  const ctx = getSharedAudioContext();
  if (!ctx) return;
  if (ctx.state === "suspended") {
    try {
      await ctx.resume();
    } catch {
      // Browser may still block until a trusted gesture
    }
  }
  const suspended = ctx.state === "suspended";
  isAudioSuspended.value = suspended;
  if (!suspended) {
    detachAutoplayResumeListeners();
  }
}

export function attachAutoplayResumeListeners(): void {
  if (gestureHandler || typeof window === "undefined") return;
  if (sharedAudioContext && sharedAudioContext.state === "running") return;
  gestureHandler = () => {
    void resumeSharedAudioContext();
  };
  window.addEventListener("pointerdown", gestureHandler, { passive: true });
  window.addEventListener("keydown", gestureHandler, { passive: true });
}

export function useGlobalAudioState() {
  return {
    isAudioSuspended,
    resumeSharedAudioContext,
  };
}

/**
 * Pipes a remote MediaStreamTrack into a Web Audio AnalyserNode (fftSize = 256,
 * intentionally NOT connected to audioCtx.destination) and computes live
 * 32-bit float RMS dBFS and peak-hold values at ~60 fps.
 */
export function useAudioMeter(
  trackRef: Ref<MediaStreamTrack | null>,
  mutedRef?: Ref<boolean>,
) {
  const MIN_DB = -60;
  const MAX_DB = 0;
  const PEAK_HOLD_MS = 1200;
  const PEAK_FALL_DB_PER_SEC = 20;
  const RMS_ATTACK = 0.65;
  const RMS_RELEASE = 0.25;
  const REF_EPSILON = 0.004;

  const rmsDb = ref(MIN_DB);
  const peakDb = ref(MIN_DB);
  const rmsNormalized = ref(0);
  const peakNormalized = ref(0);

  let sourceNode: MediaStreamAudioSourceNode | null = null;
  let analyserNode: AnalyserNode | null = null;
  let rafId: number | null = null;
  let dataArray: Float32Array<ArrayBuffer> | null = null;
  let smoothedRmsDb = MIN_DB;
  let peakHoldValue = MIN_DB;
  let peakHoldTimer = 0;
  let lastFrameTime = 0;

  const normalizeDb = (db: number): number => {
    if (!Number.isFinite(db)) return 0;
    return Math.min(1, Math.max(0, (db - MIN_DB) / (MAX_DB - MIN_DB)));
  };

  const resetLevels = () => {
    smoothedRmsDb = MIN_DB;
    peakHoldValue = MIN_DB;
    peakHoldTimer = 0;
    if (rmsDb.value !== MIN_DB) rmsDb.value = MIN_DB;
    if (peakDb.value !== MIN_DB) peakDb.value = MIN_DB;
    if (rmsNormalized.value !== 0) rmsNormalized.value = 0;
    if (peakNormalized.value !== 0) peakNormalized.value = 0;
  };

  const cleanup = () => {
    if (rafId !== null) {
      cancelAnimationFrame(rafId);
      rafId = null;
    }
    if (sourceNode) {
      try {
        sourceNode.disconnect();
      } catch {
        // ignore
      }
      sourceNode = null;
    }
    if (analyserNode) {
      try {
        analyserNode.disconnect();
      } catch {
        // ignore
      }
      analyserNode = null;
    }
    dataArray = null;
    resetLevels();
  };

  const tick = (now: number) => {
    if (!analyserNode || !dataArray) return;
    const dtMs = lastFrameTime ? Math.min(100, now - lastFrameTime) : 16;
    lastFrameTime = now;

    if (mutedRef?.value || isAudioSuspended.value || document.hidden) {
      if (mutedRef?.value) {
        resetLevels();
      }
      rafId = requestAnimationFrame(tick);
      return;
    }

    analyserNode.getFloatTimeDomainData(dataArray);
    let sumSq = 0;
    let maxSample = 0;
    for (let i = 0; i < dataArray.length; i++) {
      const sample = dataArray[i];
      sumSq += sample * sample;
      const abs = Math.abs(sample);
      if (abs > maxSample) maxSample = abs;
    }

    const rms = Math.sqrt(sumSq / dataArray.length);
    const rawRmsDb = rms > 1e-6 ? Math.max(MIN_DB, Math.min(MAX_DB, 20 * Math.log10(rms))) : MIN_DB;
    const rawPeakDb =
      maxSample > 1e-6 ? Math.max(MIN_DB, Math.min(MAX_DB, 20 * Math.log10(maxSample))) : MIN_DB;

    const alpha = rawRmsDb > smoothedRmsDb ? RMS_ATTACK : RMS_RELEASE;
    smoothedRmsDb = smoothedRmsDb + (rawRmsDb - smoothedRmsDb) * alpha;
    if (smoothedRmsDb < MIN_DB + 0.05) {
      smoothedRmsDb = MIN_DB;
    }

    if (rawPeakDb >= peakHoldValue) {
      peakHoldValue = rawPeakDb;
      peakHoldTimer = PEAK_HOLD_MS;
    } else if (peakHoldTimer > 0) {
      peakHoldTimer -= dtMs;
    } else {
      peakHoldValue = Math.max(
        MIN_DB,
        peakHoldValue - (PEAK_FALL_DB_PER_SEC * dtMs) / 1000,
      );
    }

    const nextRmsNorm = normalizeDb(smoothedRmsDb);
    const nextPeakNorm = normalizeDb(peakHoldValue);

    if (Math.abs(rmsNormalized.value - nextRmsNorm) > REF_EPSILON || (nextRmsNorm === 0 && rmsNormalized.value !== 0)) {
      rmsDb.value = smoothedRmsDb;
      rmsNormalized.value = nextRmsNorm;
    }
    if (Math.abs(peakNormalized.value - nextPeakNorm) > REF_EPSILON || (nextPeakNorm === 0 && peakNormalized.value !== 0)) {
      peakDb.value = peakHoldValue;
      peakNormalized.value = nextPeakNorm;
    }

    rafId = requestAnimationFrame(tick);
  };

  const attach = (track: MediaStreamTrack | null) => {
    cleanup();
    if (!track || track.readyState === "ended") return;

    const ctx = getSharedAudioContext();
    if (!ctx) return;
    isAudioSuspended.value = ctx.state === "suspended";

    try {
      const stream = new MediaStream([track]);
      sourceNode = ctx.createMediaStreamSource(stream);
      analyserNode = ctx.createAnalyser();
      analyserNode.fftSize = 256;
      sourceNode.connect(analyserNode);
      // Intentionally NOT connected to ctx.destination (muted by default).

      dataArray = new Float32Array(new ArrayBuffer(analyserNode.fftSize * 4));
      lastFrameTime = 0;
      rafId = requestAnimationFrame(tick);
    } catch {
      cleanup();
    }
  };

  watch(trackRef, (newTrack) => attach(newTrack), { immediate: true });
  onBeforeUnmount(cleanup);

  return {
    rmsDb,
    peakDb,
    rmsNormalized,
    peakNormalized,
  };
}
