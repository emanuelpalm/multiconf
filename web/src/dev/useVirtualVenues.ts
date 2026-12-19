import {
  DisconnectReason,
  Room,
  RoomEvent,
  Track,
  type LocalTrackPublication,
} from "livekit-client";
import { computed, onBeforeUnmount, reactive, ref, watch, type Ref } from "vue";
import type { RoutingState } from "../stores/conference";

export type VirtualAudioMode = "pulse" | "tone" | "silent";
export type VirtualVenueStatus = "stopped" | "connecting" | "connected" | "error";
export type VirtualRoutingStatus = "on-air" | "receiving" | "standby";

export interface VirtualVenueView {
  id: string;
  status: VirtualVenueStatus;
  error: string | null;
  audioMode: VirtualAudioMode;
  manualMuted: boolean;
  autoMuted: boolean;
  videoEnabled: boolean;
  routingStatus: VirtualRoutingStatus;
}

interface VenueTokenResponse {
  token: string;
  livekitUrl: string;
  roomName: string;
  identity: string;
  role: string;
  state: RoutingState;
}

interface VirtualVenueRuntime {
  room: Room | null;
  videoPub: LocalTrackPublication | null;
  audioPub: LocalTrackPublication | null;
  videoTrack: MediaStreamTrack | null;
  audioTrack: MediaStreamTrack | null;
  canvas: HTMLCanvasElement | null;
  drawTimer: ReturnType<typeof setInterval> | null;
  unmuteTimer: ReturnType<typeof setTimeout> | null;
  oscPrimary: OscillatorNode | null;
  oscHarmonic: OscillatorNode | null;
  harmonicGain: GainNode | null;
  masterGain: GainNode | null;
  audioDest: MediaStreamAudioDestinationNode | null;
  frameIndex: number;
  burstUntilMs: number;
  phaseOffset: number;
  generation: number;
}

const UNMUTE_GUARD_MS = 150;
const CANVAS_WIDTH = 1280;
const CANVAS_HEIGHT = 720;
const TARGET_FPS = 30;

const COLOR_BAR_PALETTES: string[][] = [
  ["#e5e5e5", "#eab308", "#06b6d4", "#22c55e", "#d946ef", "#ef4444", "#3b82f6", "#18181b"],
  ["#06b6d4", "#e5e5e5", "#eab308", "#d946ef", "#22c55e", "#3b82f6", "#ef4444", "#18181b"],
  ["#22c55e", "#06b6d4", "#e5e5e5", "#ef4444", "#eab308", "#d946ef", "#3b82f6", "#18181b"],
  ["#d946ef", "#22c55e", "#3b82f6", "#e5e5e5", "#06b6d4", "#eab308", "#ef4444", "#18181b"],
];

const VENUE_FREQUENCIES = [440.0, 554.37, 329.63, 392.0, 493.88, 659.25];

function hashVenueId(id: string): number {
  let h = 2166136261;
  for (let i = 0; i < id.length; i++) {
    h ^= id.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  return h >>> 0;
}

function venuePaletteIndex(id: string): number {
  const lower = id.toLowerCase();
  if (lower === "venue-a") return 0;
  if (lower === "venue-b") return 1;
  return hashVenueId(id) % COLOR_BAR_PALETTES.length;
}

function venueFrequency(id: string): number {
  const lower = id.toLowerCase();
  if (lower === "venue-a") return 440.0; // A4
  if (lower === "venue-b") return 554.37; // C#5
  return VENUE_FREQUENCIES[hashVenueId(id) % VENUE_FREQUENCIES.length];
}

function formatVenueLabel(id: string): string {
  return id
    .split("-")
    .map((part) => part.charAt(0).toUpperCase() + part.slice(1))
    .join(" ");
}

function parseRoutingMetadata(raw: string | undefined): RoutingState | null {
  if (!raw) return null;
  try {
    const parsed = JSON.parse(raw) as Partial<RoutingState>;
    if (typeof parsed.activeVenue === "string") {
      return {
        activeVenue: parsed.activeVenue,
        autoMuteReceivingVenue:
          typeof parsed.autoMuteReceivingVenue === "boolean"
            ? parsed.autoMuteReceivingVenue
            : true,
        updatedAt: typeof parsed.updatedAt === "number" ? parsed.updatedAt : Date.now(),
      };
    }
  } catch {
    // ignore malformed metadata
  }
  return null;
}

function formatClock(now: Date): string {
  const hh = String(now.getHours()).padStart(2, "0");
  const mm = String(now.getMinutes()).padStart(2, "0");
  const ss = String(now.getSeconds()).padStart(2, "0");
  const ms = String(now.getMilliseconds()).padStart(3, "0");
  return `${hh}:${mm}:${ss}.${ms}`;
}

export function useVirtualVenues(venueIds: Ref<string[]>) {
  const views = reactive<Record<string, VirtualVenueView>>({});
  const runtimes = new Map<string, VirtualVenueRuntime>();
  const busyAll = ref(false);

  let sharedAudioCtx: AudioContext | null = null;

  function ensureAudioContext(): AudioContext | null {
    if (typeof window === "undefined") return null;
    const AudioCtx =
      window.AudioContext ||
      (window as unknown as { webkitAudioContext?: typeof AudioContext }).webkitAudioContext;
    if (!AudioCtx) return null;
    if (!sharedAudioCtx) {
      sharedAudioCtx = new AudioCtx();
    }
    if (sharedAudioCtx.state === "suspended") {
      void sharedAudioCtx.resume().catch(() => {});
    }
    return sharedAudioCtx;
  }

  function ensureVenueState(id: string): VirtualVenueView {
    if (!views[id]) {
      views[id] = {
        id,
        status: "stopped",
        error: null,
        audioMode: "pulse",
        manualMuted: false,
        autoMuted: false,
        videoEnabled: true,
        routingStatus: "standby",
      };
    }
    if (!runtimes.has(id)) {
      runtimes.set(id, {
        room: null,
        videoPub: null,
        audioPub: null,
        videoTrack: null,
        audioTrack: null,
        canvas: null,
        drawTimer: null,
        unmuteTimer: null,
        oscPrimary: null,
        oscHarmonic: null,
        harmonicGain: null,
        masterGain: null,
        audioDest: null,
        frameIndex: 0,
        burstUntilMs: 0,
        phaseOffset: (hashVenueId(id) % 1000) / 100,
        generation: 0,
      });
    }
    return views[id];
  }

  watch(
    venueIds,
    (ids) => {
      for (const id of ids) {
        ensureVenueState(id);
      }
    },
    { immediate: true },
  );

  const venueList = computed<VirtualVenueView[]>(() =>
    venueIds.value.map((id) => ensureVenueState(id)),
  );

  const activeCount = computed(
    () =>
      venueList.value.filter(
        (v) => v.status === "connected" || v.status === "connecting",
      ).length,
  );

  function computeAudioGain(view: VirtualVenueView, rt: VirtualVenueRuntime, nowMs: number): number {
    if (view.autoMuted || view.manualMuted) {
      return 0;
    }
    if (nowMs < rt.burstUntilMs) {
      return 0.55;
    }
    if (view.audioMode === "silent") {
      return 0;
    }
    if (view.audioMode === "tone") {
      return 0.1;
    }
    // Modulated speech-like cadence so VU meters visibly move and show peaks
    const t = nowMs / 1000 + rt.phaseOffset;
    const phrase = 0.5 + 0.5 * Math.sin(t * 1.15);
    if (phrase < 0.22) {
      return 0.008;
    }
    const syllable = 0.5 + 0.5 * Math.sin(t * 7.3 + Math.sin(t * 2.9));
    return 0.04 + 0.22 * phrase * (0.35 + 0.65 * syllable);
  }

  function syncAudioPublicationMute(id: string) {
    const view = views[id];
    const rt = runtimes.get(id);
    if (!view || !rt) return;

    const shouldMute = view.autoMuted || view.manualMuted;
    if (rt.masterGain && sharedAudioCtx) {
      const target = shouldMute ? 0 : computeAudioGain(view, rt, performance.now());
      rt.masterGain.gain.setTargetAtTime(target, sharedAudioCtx.currentTime, 0.015);
    }
    if (rt.audioPub) {
      if (shouldMute && !rt.audioPub.isMuted) {
        void rt.audioPub.mute().catch(() => {});
      } else if (!shouldMute && rt.audioPub.isMuted) {
        void rt.audioPub.unmute().catch(() => {});
      }
    }
  }

  function applyRoutingState(id: string, routing: RoutingState) {
    const view = views[id];
    const rt = runtimes.get(id);
    if (!view || !rt) return;

    const isActive = routing.activeVenue === id;
    const isReceiving = routing.activeVenue !== "none" && routing.activeVenue !== id;
    view.routingStatus = isActive ? "on-air" : isReceiving ? "receiving" : "standby";

    const shouldAutoMute = isReceiving && routing.autoMuteReceivingVenue;
    if (shouldAutoMute) {
      if (rt.unmuteTimer !== null) {
        clearTimeout(rt.unmuteTimer);
        rt.unmuteTimer = null;
      }
      view.autoMuted = true;
      syncAudioPublicationMute(id);
    } else if (view.autoMuted) {
      if (rt.unmuteTimer === null) {
        const expectedGen = rt.generation;
        rt.unmuteTimer = setTimeout(() => {
          rt.unmuteTimer = null;
          if (rt.generation !== expectedGen) return;
          view.autoMuted = false;
          syncAudioPublicationMute(id);
        }, UNMUTE_GUARD_MS);
      }
    } else {
      syncAudioPublicationMute(id);
    }
  }

  function drawFrame(
    ctx: CanvasRenderingContext2D,
    view: VirtualVenueView,
    rt: VirtualVenueRuntime,
    bars: string[],
  ) {
    const barEndY = Math.floor(CANVAS_HEIGHT * 0.72);
    const barW = CANVAS_WIDTH / bars.length;

    // Top 72%: color bars
    for (let i = 0; i < bars.length; i++) {
      ctx.fillStyle = bars[i];
      ctx.fillRect(Math.floor(i * barW), 0, Math.ceil(barW) + 1, barEndY);
    }

    // Center telemetry card
    const cardW = 540;
    const cardH = 196;
    const cardX = (CANVAS_WIDTH - cardW) / 2;
    const cardY = (barEndY - cardH) / 2;
    ctx.fillStyle = "rgba(9, 9, 11, 0.84)";
    ctx.fillRect(cardX, cardY, cardW, cardH);

    const accent =
      view.routingStatus === "on-air"
        ? "#f43f5e"
        : view.routingStatus === "receiving"
          ? "#38bdf8"
          : "#52525b";
    ctx.strokeStyle = accent;
    ctx.lineWidth = 4;
    ctx.strokeRect(cardX, cardY, cardW, cardH);

    ctx.fillStyle = "#f4f4f5";
    ctx.font = "bold 54px ui-sans-serif, system-ui, sans-serif";
    ctx.textAlign = "center";
    ctx.textBaseline = "middle";
    ctx.fillText(formatVenueLabel(view.id).toUpperCase(), CANVAS_WIDTH / 2, cardY + 62);

    // Status pill
    const statusText =
      view.routingStatus === "on-air"
        ? "ON AIR"
        : view.routingStatus === "receiving"
          ? "RECEIVING"
          : "STANDBY";
    const micText = view.autoMuted
      ? "MIC AUTO-MUTED"
      : view.manualMuted
        ? "MIC MUTED"
        : `AUDIO: ${view.audioMode.toUpperCase()}`;

    ctx.fillStyle = accent;
    ctx.font = "bold 24px ui-monospace, SFMono-Regular, monospace";
    ctx.fillText(`${statusText}  •  ${micText}`, CANVAS_WIDTH / 2, cardY + 124);

    ctx.fillStyle = "#a1a1aa";
    ctx.font = "18px ui-monospace, SFMono-Regular, monospace";
    ctx.fillText(`VIRTUAL DEV VENUE (${view.id})`, CANVAS_WIDTH / 2, cardY + 166);

    // Bottom 28%: dark slate telemetry strip with moving sweep bar
    ctx.fillStyle = "#18181b";
    ctx.fillRect(0, barEndY, CANVAS_WIDTH, CANVAS_HEIGHT - barEndY);

    const sweepX = (rt.frameIndex * 14) % CANVAS_WIDTH;
    ctx.fillStyle = "#e4e4e7";
    ctx.fillRect(sweepX, barEndY + 20, 110, 28);
    if (sweepX + 110 > CANVAS_WIDTH) {
      ctx.fillRect(0, barEndY + 20, sweepX + 110 - CANVAS_WIDTH, 28);
    }

    // 1 Hz pulse marker
    if (rt.frameIndex % TARGET_FPS < 4) {
      ctx.fillStyle = "#f43f5e";
      ctx.fillRect(36, barEndY + 86, 22, 22);
    } else {
      ctx.fillStyle = "#3f3f46";
      ctx.fillRect(36, barEndY + 86, 22, 22);
    }

    ctx.textAlign = "left";
    ctx.fillStyle = "#e4e4e7";
    ctx.font = "bold 28px ui-monospace, SFMono-Regular, monospace";
    ctx.fillText(formatClock(new Date()), 76, barEndY + 98);

    ctx.textAlign = "right";
    ctx.fillStyle = "#a1a1aa";
    ctx.font = "24px ui-monospace, SFMono-Regular, monospace";
    ctx.fillText(
      `FRAME #${String(rt.frameIndex).padStart(6, "0")}  •  ${TARGET_FPS} FPS`,
      CANVAS_WIDTH - 36,
      barEndY + 98,
    );

    rt.frameIndex += 1;
  }

  async function cleanupRuntime(id: string, nextStatus: VirtualVenueStatus, error: string | null) {
    const view = views[id];
    const rt = runtimes.get(id);
    if (!view || !rt) return;

    rt.generation += 1;
    if (rt.drawTimer !== null) {
      clearInterval(rt.drawTimer);
      rt.drawTimer = null;
    }
    if (rt.unmuteTimer !== null) {
      clearTimeout(rt.unmuteTimer);
      rt.unmuteTimer = null;
    }

    const room = rt.room;
    rt.room = null;
    rt.videoPub = null;
    rt.audioPub = null;

    if (room) {
      room.removeAllListeners();
      await room.disconnect().catch(() => {});
    }

    if (rt.videoTrack) {
      rt.videoTrack.stop();
      rt.videoTrack = null;
    }
    if (rt.audioTrack) {
      rt.audioTrack.stop();
      rt.audioTrack = null;
    }

    for (const node of [rt.oscPrimary, rt.oscHarmonic]) {
      if (node) {
        try {
          node.stop();
          node.disconnect();
        } catch {
          // ignore
        }
      }
    }
    for (const node of [rt.harmonicGain, rt.masterGain, rt.audioDest]) {
      if (node) {
        try {
          node.disconnect();
        } catch {
          // ignore
        }
      }
    }
    rt.oscPrimary = null;
    rt.oscHarmonic = null;
    rt.harmonicGain = null;
    rt.masterGain = null;
    rt.audioDest = null;
    rt.canvas = null;

    view.status = nextStatus;
    view.error = error;
    view.autoMuted = false;
    view.routingStatus = "standby";
  }

  async function startVenue(id: string): Promise<void> {
    const view = ensureVenueState(id);
    const rt = runtimes.get(id)!;

    if (view.status === "connecting" || view.status === "connected") {
      return;
    }

    const gen = ++rt.generation;
    view.status = "connecting";
    view.error = null;
    view.autoMuted = false;

    const audioCtx = ensureAudioContext();

    let tokenData: VenueTokenResponse;
    try {
      const res = await fetch("/api/dev/venue-token", {
        method: "POST",
        headers: { "content-type": "application/json" },
        credentials: "same-origin",
        body: JSON.stringify({ venueId: id }),
      });
      if (gen !== rt.generation) return;
      if (!res.ok) {
        const err = (await res.json().catch(() => ({}))) as { error?: string };
        throw new Error(err.error ?? `HTTP ${res.status}`);
      }
      tokenData = (await res.json()) as VenueTokenResponse;
    } catch (err) {
      if (gen !== rt.generation) return;
      await cleanupRuntime(
        id,
        "error",
        err instanceof Error ? err.message : "Failed to fetch dev venue token",
      );
      return;
    }

    if (gen !== rt.generation) return;

    const room = new Room({
      adaptiveStream: false,
      dynacast: false,
    });
    rt.room = room;

    room.on(RoomEvent.RoomMetadataChanged, (metadata) => {
      if (gen !== rt.generation) return;
      const parsed = parseRoutingMetadata(metadata);
      if (parsed) {
        applyRoutingState(id, parsed);
      }
    });

    room.on(RoomEvent.Disconnected, (reason) => {
      if (gen !== rt.generation) return;
      const msg =
        reason === DisconnectReason.DUPLICATE_IDENTITY
          ? "Replaced by another client using this venue ID"
          : null;
      void cleanupRuntime(id, msg ? "error" : "stopped", msg);
    });

    try {
      await room.connect(tokenData.livekitUrl, tokenData.token, {
        autoSubscribe: false,
      });
      if (gen !== rt.generation) {
        room.removeAllListeners();
        await room.disconnect().catch(() => {});
        return;
      }

      // Build synthetic 720p canvas video track
      const canvas = document.createElement("canvas");
      canvas.width = CANVAS_WIDTH;
      canvas.height = CANVAS_HEIGHT;
      const ctx = canvas.getContext("2d");
      if (!ctx) {
        throw new Error("Could not initialize 2D canvas context");
      }
      rt.canvas = canvas;
      rt.frameIndex = 0;

      const bars = COLOR_BAR_PALETTES[venuePaletteIndex(id)];
      drawFrame(ctx, view, rt, bars);

      const canvasStream = canvas.captureStream(TARGET_FPS);
      const videoTrack = canvasStream.getVideoTracks()[0];
      if (!videoTrack) {
        throw new Error("Browser failed to capture canvas video track");
      }
      rt.videoTrack = videoTrack;

      // Build synthetic Web Audio track
      if (audioCtx) {
        const freq = venueFrequency(id);
        const oscPrimary = audioCtx.createOscillator();
        oscPrimary.type = "sine";
        oscPrimary.frequency.value = freq;

        const oscHarmonic = audioCtx.createOscillator();
        oscHarmonic.type = "sine";
        oscHarmonic.frequency.value = freq * 2;

        const harmonicGain = audioCtx.createGain();
        harmonicGain.gain.value = 0.22;

        const masterGain = audioCtx.createGain();
        masterGain.gain.value = 0;

        const dest = audioCtx.createMediaStreamDestination();

        oscPrimary.connect(masterGain);
        oscHarmonic.connect(harmonicGain);
        harmonicGain.connect(masterGain);
        masterGain.connect(dest);

        oscPrimary.start();
        oscHarmonic.start();

        rt.oscPrimary = oscPrimary;
        rt.oscHarmonic = oscHarmonic;
        rt.harmonicGain = harmonicGain;
        rt.masterGain = masterGain;
        rt.audioDest = dest;
        rt.audioTrack = dest.stream.getAudioTracks()[0] ?? null;
      }

      // Apply initial routing metadata before publishing audio so we never emit
      // an unmuted burst when joining a room where another venue is already live.
      const initialRouting = parseRoutingMetadata(room.metadata) ?? tokenData.state;
      if (initialRouting) {
        applyRoutingState(id, initialRouting);
      }

      const videoPub = await room.localParticipant.publishTrack(videoTrack, {
        name: "venue-video",
        source: Track.Source.Camera,
        simulcast: true,
        videoEncoding: {
          maxBitrate: 1_500_000,
          maxFramerate: TARGET_FPS,
        },
      });
      if (gen !== rt.generation) {
        await cleanupRuntime(id, "stopped", null);
        return;
      }
      rt.videoPub = videoPub;
      if (!view.videoEnabled) {
        await videoPub.mute().catch(() => {});
      }

      if (rt.audioTrack) {
        const audioPub = await room.localParticipant.publishTrack(rt.audioTrack, {
          name: "venue-audio",
          source: Track.Source.Microphone,
          dtx: false,
          red: true,
          audioPreset: { maxBitrate: 64_000 },
        });
        if (gen !== rt.generation) {
          await cleanupRuntime(id, "stopped", null);
          return;
        }
        rt.audioPub = audioPub;
        syncAudioPublicationMute(id);
      }

      // Use setInterval rather than rAF so virtual feeds keep pumping frames
      // even when the browser tab is backgrounded.
      rt.drawTimer = setInterval(() => {
        if (gen !== rt.generation) return;
        drawFrame(ctx, view, rt, bars);
        if (rt.masterGain && sharedAudioCtx) {
          const targetGain = computeAudioGain(view, rt, performance.now());
          rt.masterGain.gain.setTargetAtTime(targetGain, sharedAudioCtx.currentTime, 0.02);
        }
      }, Math.round(1000 / TARGET_FPS));

      view.status = "connected";
    } catch (err) {
      if (gen !== rt.generation) return;
      await cleanupRuntime(
        id,
        "error",
        err instanceof Error ? err.message : "Failed to connect virtual venue",
      );
    }
  }

  async function stopVenue(id: string): Promise<void> {
    await cleanupRuntime(id, "stopped", null);
  }

  async function startAll(): Promise<void> {
    busyAll.value = true;
    try {
      await Promise.all(venueIds.value.map((id) => startVenue(id)));
    } finally {
      busyAll.value = false;
    }
  }

  async function stopAll(): Promise<void> {
    busyAll.value = true;
    try {
      await Promise.all(venueIds.value.map((id) => stopVenue(id)));
    } finally {
      busyAll.value = false;
    }
  }

  function setAudioMode(id: string, mode: VirtualAudioMode) {
    const view = ensureVenueState(id);
    view.audioMode = mode;
    syncAudioPublicationMute(id);
  }

  function toggleManualMute(id: string) {
    const view = ensureVenueState(id);
    view.manualMuted = !view.manualMuted;
    syncAudioPublicationMute(id);
  }

  async function toggleVideo(id: string) {
    const view = ensureVenueState(id);
    const rt = runtimes.get(id);
    view.videoEnabled = !view.videoEnabled;
    if (rt?.videoPub) {
      if (view.videoEnabled) {
        await rt.videoPub.unmute().catch(() => {});
      } else {
        await rt.videoPub.mute().catch(() => {});
      }
    }
  }

  function triggerAudioBurst(id: string) {
    const rt = runtimes.get(id);
    if (!rt) return;
    rt.burstUntilMs = performance.now() + 450;
  }

  onBeforeUnmount(() => {
    for (const id of Array.from(runtimes.keys())) {
      void cleanupRuntime(id, "stopped", null);
    }
    if (sharedAudioCtx) {
      void sharedAudioCtx.close().catch(() => {});
      sharedAudioCtx = null;
    }
  });

  return {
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
  };
}
