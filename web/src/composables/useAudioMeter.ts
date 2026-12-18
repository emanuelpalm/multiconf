import { onBeforeUnmount, ref, watch, type Ref } from "vue";

// Shared singleton AudioContext so all venue meters stay synchronized and
// a single user gesture resumes all meters together.
let sharedAudioContext: AudioContext | null = null;
const isAudioSuspended = ref(false);
let gestureListenerAttached = false;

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
      if (sharedAudioContext) {
        isAudioSuspended.value = sharedAudioContext.state === "suspended";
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
  isAudioSuspended.value = ctx.state === "suspended";
}

export function attachAutoplayResumeListeners(): void {
  if (gestureListenerAttached || typeof window === "undefined") return;
  gestureListenerAttached = true;
  const handler = () => {
    void resumeSharedAudioContext();
  };
  window.addEventListener("pointerdown", handler, { passive: true });
  window.addEventListener("keydown", handler, { passive: true });
}

export function useGlobalAudioState() {
  return {
    isAudioSuspended,
    resumeSharedAudioContext,
  };
}

/**
 * Pipes a remote MediaStreamTrack into a Web Audio AnalyserNode (fftSize = 256,
 * intentionally NOT connected to audioCtx.destination) and computes live RMS dBFS
 * and peak-hold values at ~60 fps.
 */
export function useAudioMeter(trackRef: Ref<MediaStreamTrack | null>) {
  const rmsDb = ref(-60);
  const peakDb = ref(-60);
  const rmsNormalized = ref(0);
  const peakNormalized = ref(0);

  let sourceNode: MediaStreamAudioSourceNode | null = null;
  let analyserNode: AnalyserNode | null = null;
  let rafId: number | null = null;
  let dataArray: Uint8Array<ArrayBuffer> | null = null;
  let peakHoldValue = -60;
  let peakHoldTimer = 0;
  let lastFrameTime = 0;

  const MIN_DB = -60;
  const MAX_DB = 0;
  const PEAK_HOLD_MS = 1200;
  const PEAK_FALL_DB_PER_SEC = 20;

  const normalizeDb = (db: number): number => {
    if (!Number.isFinite(db)) return 0;
    return Math.min(1, Math.max(0, (db - MIN_DB) / (MAX_DB - MIN_DB)));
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
    peakHoldValue = MIN_DB;
    rmsDb.value = MIN_DB;
    peakDb.value = MIN_DB;
    rmsNormalized.value = 0;
    peakNormalized.value = 0;
  };

  const tick = (now: number) => {
    if (!analyserNode || !dataArray) return;
    const dtMs = lastFrameTime ? Math.min(100, now - lastFrameTime) : 16;
    lastFrameTime = now;

    analyserNode.getByteTimeDomainData(dataArray);
    let sumSq = 0;
    let maxSample = 0;
    for (let i = 0; i < dataArray.length; i++) {
      const sample = (dataArray[i] - 128) / 128;
      sumSq += sample * sample;
      const abs = Math.abs(sample);
      if (abs > maxSample) maxSample = abs;
    }

    const rms = Math.sqrt(sumSq / dataArray.length);
    const currentRmsDb = rms > 1e-6 ? Math.max(MIN_DB, 20 * Math.log10(rms)) : MIN_DB;
    const currentPeakDb =
      maxSample > 1e-6 ? Math.max(MIN_DB, 20 * Math.log10(maxSample)) : MIN_DB;

    if (currentPeakDb >= peakHoldValue) {
      peakHoldValue = currentPeakDb;
      peakHoldTimer = PEAK_HOLD_MS;
    } else if (peakHoldTimer > 0) {
      peakHoldTimer -= dtMs;
    } else {
      peakHoldValue = Math.max(
        MIN_DB,
        peakHoldValue - (PEAK_FALL_DB_PER_SEC * dtMs) / 1000,
      );
    }

    rmsDb.value = currentRmsDb;
    peakDb.value = peakHoldValue;
    rmsNormalized.value = normalizeDb(currentRmsDb);
    peakNormalized.value = normalizeDb(peakHoldValue);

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
      analyserNode.smoothingTimeConstant = 0.35;
      sourceNode.connect(analyserNode);
      // Intentionally NOT connected to ctx.destination (muted by default).

      dataArray = new Uint8Array(new ArrayBuffer(analyserNode.fftSize));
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
