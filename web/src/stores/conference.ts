import {
  ConnectionState,
  Room,
  RoomEvent,
  Track,
  VideoQuality,
  type RemoteParticipant,
  type RemoteTrack,
  type RemoteTrackPublication,
} from "livekit-client";
import { defineStore } from "pinia";
import { computed, markRaw, ref, shallowRef } from "vue";

export type WebRole = "orchestrator" | "viewer";

export interface RoutingState {
  activeVenue: string;
  autoMuteReceivingVenue: boolean;
  updatedAt: number;
}

export interface VenueMedia {
  id: string;
  connected: boolean;
  videoTrack: RemoteTrack | null;
  audioTrack: RemoteTrack | null;
  audioMediaStreamTrack: MediaStreamTrack | null;
  audioMuted: boolean;
  videoMuted: boolean;
}

interface TokenResponse {
  token: string;
  livekitUrl: string;
  roomName: string;
  identity: string;
  role: WebRole;
  venues: string[];
  state: RoutingState;
}

const BACKOFF_STEPS_MS = [1000, 2000, 4000, 8000, 15000];

export const useConferenceStore = defineStore("conference", () => {
  const authLoading = ref(true);
  const authenticated = ref(false);
  const role = ref<WebRole | null>(null);
  const loginError = ref<string | null>(null);

  const roomName = ref("conference-main");
  const identity = ref("");
  const venues = ref<string[]>(["venue-a", "venue-b"]);
  const routingState = ref<RoutingState>({
    activeVenue: "none",
    autoMuteReceivingVenue: true,
    updatedAt: 0,
  });

  const connectionState = ref<ConnectionState>(ConnectionState.Disconnected);
  const reconnecting = ref(false);
  const reconnectAttempt = ref(0);
  const controlError = ref<string | null>(null);
  const isUpdatingRoute = ref(false);

  // Per-venue live media state keyed by venueId
  const venueMediaMap = ref<Record<string, VenueMedia>>({});
  const activeRoom = shallowRef<Room | null>(null);

  let reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  let manualDisconnect = false;

  const isOrchestrator = computed(() => role.value === "orchestrator");

  const venueList = computed<VenueMedia[]>(() =>
    venues.value.map((id) => venueMediaMap.value[id] ?? createEmptyVenue(id)),
  );

  function createEmptyVenue(id: string): VenueMedia {
    return {
      id,
      connected: false,
      videoTrack: null,
      audioTrack: null,
      audioMediaStreamTrack: null,
      audioMuted: true,
      videoMuted: true,
    };
  }

  function ensureVenueEntry(id: string): VenueMedia {
    if (!venueMediaMap.value[id]) {
      venueMediaMap.value[id] = createEmptyVenue(id);
    }
    return venueMediaMap.value[id];
  }

  function parseRoomMetadata(raw: string | undefined) {
    if (!raw) return;
    try {
      const parsed = JSON.parse(raw) as Partial<RoutingState>;
      if (typeof parsed.activeVenue === "string") {
        routingState.value = {
          activeVenue: parsed.activeVenue,
          autoMuteReceivingVenue:
            typeof parsed.autoMuteReceivingVenue === "boolean"
              ? parsed.autoMuteReceivingVenue
              : routingState.value.autoMuteReceivingVenue,
          updatedAt:
            typeof parsed.updatedAt === "number" ? parsed.updatedAt : Date.now(),
        };
      }
    } catch {
      // Ignore malformed metadata
    }
  }

  function syncParticipant(participant: RemoteParticipant) {
    if (!venues.value.includes(participant.identity)) return;
    const entry = ensureVenueEntry(participant.identity);
    entry.connected = true;

    let foundVideo: RemoteTrack | null = null;
    let foundAudio: RemoteTrack | null = null;
    let audioMuted = true;
    let videoMuted = true;

    participant.trackPublications.forEach((pub) => {
      if (pub.kind === Track.Kind.Video) {
        videoMuted = pub.isMuted;
        if (pub.track) {
          pub.setVideoQuality(VideoQuality.LOW);
          foundVideo = markRaw(pub.track);
        }
      } else if (pub.kind === Track.Kind.Audio) {
        audioMuted = pub.isMuted;
        if (pub.track) {
          foundAudio = markRaw(pub.track);
        }
      }
    });

    entry.videoTrack = foundVideo;
    entry.audioTrack = foundAudio;
    entry.audioMediaStreamTrack = foundAudio
      ? markRaw((foundAudio as RemoteTrack).mediaStreamTrack)
      : null;
    entry.audioMuted = audioMuted;
    entry.videoMuted = videoMuted;
  }

  function clearParticipant(participantIdentity: string) {
    if (!venues.value.includes(participantIdentity)) return;
    venueMediaMap.value[participantIdentity] = createEmptyVenue(participantIdentity);
  }

  function resetAllVenues() {
    const next: Record<string, VenueMedia> = {};
    for (const id of venues.value) {
      next[id] = createEmptyVenue(id);
    }
    venueMediaMap.value = next;
  }

  function clearReconnectTimer() {
    if (reconnectTimer !== null) {
      clearTimeout(reconnectTimer);
      reconnectTimer = null;
    }
  }

  function scheduleReconnect() {
    if (manualDisconnect || !authenticated.value) return;
    clearReconnectTimer();
    const idx = Math.min(reconnectAttempt.value, BACKOFF_STEPS_MS.length - 1);
    const delay = BACKOFF_STEPS_MS[idx];
    reconnectAttempt.value += 1;
    reconnecting.value = true;
    reconnectTimer = setTimeout(() => {
      void connectLiveKit();
    }, delay);
  }

  async function checkSession() {
    authLoading.value = true;
    try {
      const res = await fetch("/api/auth/me", { credentials: "same-origin" });
      if (!res.ok) {
        authenticated.value = false;
        role.value = null;
        return;
      }
      const data = (await res.json()) as { authenticated: boolean; role?: WebRole };
      authenticated.value = Boolean(data.authenticated);
      role.value = data.role ?? null;
      if (authenticated.value) {
        await connectLiveKit();
      }
    } catch {
      authenticated.value = false;
      role.value = null;
    } finally {
      authLoading.value = false;
    }
  }

  async function login(password: string): Promise<boolean> {
    loginError.value = null;
    try {
      const res = await fetch("/api/auth/login", {
        method: "POST",
        headers: { "content-type": "application/json" },
        credentials: "same-origin",
        body: JSON.stringify({ password }),
      });
      if (!res.ok) {
        const err = (await res.json().catch(() => ({}))) as { error?: string };
        loginError.value = err.error ?? "Invalid password";
        return false;
      }
      const data = (await res.json()) as { role: WebRole };
      authenticated.value = true;
      role.value = data.role;
      manualDisconnect = false;
      await connectLiveKit();
      return true;
    } catch {
      loginError.value = "Unable to reach control server";
      return false;
    }
  }

  async function logout() {
    manualDisconnect = true;
    clearReconnectTimer();
    await disconnectLiveKit();
    await fetch("/api/auth/logout", {
      method: "POST",
      credentials: "same-origin",
    }).catch(() => {});
    authenticated.value = false;
    role.value = null;
    controlError.value = null;
    resetAllVenues();
  }

  async function disconnectLiveKit() {
    if (activeRoom.value) {
      const r = activeRoom.value;
      activeRoom.value = null;
      r.removeAllListeners();
      await r.disconnect().catch(() => {});
    }
    connectionState.value = ConnectionState.Disconnected;
    reconnecting.value = false;
  }

  async function connectLiveKit() {
    if (!authenticated.value) return;
    clearReconnectTimer();
    await disconnectLiveKit();
    manualDisconnect = false;

    let tokenData: TokenResponse;
    try {
      const res = await fetch("/api/token", {
        method: "POST",
        credentials: "same-origin",
      });
      if (res.status === 401) {
        authenticated.value = false;
        role.value = null;
        return;
      }
      if (!res.ok) {
        controlError.value = "Failed to acquire conference token — retrying...";
        scheduleReconnect();
        return;
      }
      tokenData = (await res.json()) as TokenResponse;
    } catch {
      controlError.value = "Control server unreachable — retrying...";
      scheduleReconnect();
      return;
    }

    roomName.value = tokenData.roomName;
    identity.value = tokenData.identity;
    role.value = tokenData.role;
    venues.value = tokenData.venues;
    routingState.value = tokenData.state;
    resetAllVenues();

    const room = markRaw(
      new Room({
        adaptiveStream: false,
        dynacast: false,
      }),
    );

    room.on(RoomEvent.RoomMetadataChanged, (metadata) => {
      parseRoomMetadata(metadata);
    });

    room.on(RoomEvent.ConnectionStateChanged, (state) => {
      connectionState.value = state;
    });

    room.on(RoomEvent.Reconnecting, () => {
      reconnecting.value = true;
    });

    room.on(RoomEvent.Reconnected, () => {
      reconnecting.value = false;
      reconnectAttempt.value = 0;
      controlError.value = null;
      parseRoomMetadata(room.metadata);
      room.remoteParticipants.forEach((p) => syncParticipant(p));
    });

    room.on(RoomEvent.Disconnected, () => {
      resetAllVenues();
      if (!manualDisconnect) {
        scheduleReconnect();
      }
    });

    room.on(RoomEvent.ParticipantConnected, (participant) => {
      syncParticipant(participant);
    });

    room.on(RoomEvent.ParticipantDisconnected, (participant) => {
      clearParticipant(participant.identity);
    });

    room.on(
      RoomEvent.TrackSubscribed,
      (
        _track: RemoteTrack,
        publication: RemoteTrackPublication,
        participant: RemoteParticipant,
      ) => {
        if (publication.kind === Track.Kind.Video) {
          publication.setVideoQuality(VideoQuality.LOW);
        }
        syncParticipant(participant);
      },
    );

    room.on(
      RoomEvent.TrackUnsubscribed,
      (_track, _publication, participant) => {
        syncParticipant(participant);
      },
    );

    room.on(RoomEvent.TrackMuted, (_publication, participant) => {
      if (participant.identity !== room.localParticipant.identity) {
        syncParticipant(participant as RemoteParticipant);
      }
    });

    room.on(RoomEvent.TrackUnmuted, (_publication, participant) => {
      if (participant.identity !== room.localParticipant.identity) {
        syncParticipant(participant as RemoteParticipant);
      }
    });

    activeRoom.value = room;

    try {
      await room.connect(tokenData.livekitUrl, tokenData.token, {
        autoSubscribe: true,
      });
      controlError.value = null;
      reconnecting.value = false;
      reconnectAttempt.value = 0;
      parseRoomMetadata(room.metadata);
      room.remoteParticipants.forEach((p) => syncParticipant(p));
    } catch {
      controlError.value = "Unable to connect to LiveKit SFU — retrying...";
      scheduleReconnect();
    }
  }

  async function updateRoute(patch: {
    activeVenue?: string;
    autoMuteReceivingVenue?: boolean;
  }) {
    if (!isOrchestrator.value) return;
    isUpdatingRoute.value = true;
    controlError.value = null;
    try {
      const res = await fetch("/api/route", {
        method: "POST",
        headers: { "content-type": "application/json" },
        credentials: "same-origin",
        body: JSON.stringify(patch),
      });
      if (!res.ok) {
        const err = (await res.json().catch(() => ({}))) as { error?: string };
        controlError.value = err.error ?? "Failed to update routing";
        return;
      }
      const nextState = (await res.json()) as RoutingState;
      routingState.value = nextState;
    } catch {
      controlError.value = "Network error updating routing state";
    } finally {
      isUpdatingRoute.value = false;
    }
  }

  return {
    authLoading,
    authenticated,
    role,
    isOrchestrator,
    loginError,
    roomName,
    identity,
    venues,
    venueList,
    routingState,
    connectionState,
    reconnecting,
    reconnectAttempt,
    controlError,
    isUpdatingRoute,
    checkSession,
    login,
    logout,
    updateRoute,
    disconnectLiveKit,
  };
});
