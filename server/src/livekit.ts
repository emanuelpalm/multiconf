import { AccessToken, RoomServiceClient } from "livekit-server-sdk";
import type { RoutingState, ServerConfig } from "./config.js";

export interface LiveKitTokenParams {
  identity: string;
  name?: string;
  canPublish: boolean;
  canSubscribe: boolean;
  canPublishData?: boolean;
}

export interface LiveKitService {
  /**
   * Ensures the conference room exists. If the room already exists with valid
   * RoutingState metadata, returns that live state instead of overwriting it so
   * control-server restarts never black out an ongoing conference.
   */
  ensureRoom(fallbackState: RoutingState): Promise<RoutingState>;
  /**
   * Ensures the conference room exists and writes authoritative RoutingState
   * metadata to LiveKit.
   */
  updateRoomMetadata(state: RoutingState): Promise<void>;
  createToken(params: LiveKitTokenParams): Promise<string>;
}

const TOKEN_TTL = "12h";
// LiveKit treats emptyTimeout=0 as "unset" (300s default). Use explicit long
// timeouts so the conference room survives breaks and brief disconnects.
const ROOM_EMPTY_TIMEOUT_SECS = 60 * 60 * 24; // 24 hours
const ROOM_DEPARTURE_TIMEOUT_SECS = 60 * 60; // 1 hour

export function parseRoutingStateMetadata(
  raw: string | undefined,
  allowedVenues: string[],
): RoutingState | null {
  if (!raw || raw.trim().length === 0) return null;
  try {
    const parsed = JSON.parse(raw) as Partial<RoutingState>;
    if (typeof parsed.activeVenue !== "string") return null;
    if (
      parsed.activeVenue !== "none" &&
      !allowedVenues.includes(parsed.activeVenue)
    ) {
      return null;
    }
    if (typeof parsed.autoMuteReceivingVenue !== "boolean") return null;
    const updatedAt =
      typeof parsed.updatedAt === "number" && Number.isFinite(parsed.updatedAt)
        ? parsed.updatedAt
        : Date.now();
    return {
      activeVenue: parsed.activeVenue,
      autoMuteReceivingVenue: parsed.autoMuteReceivingVenue,
      updatedAt,
    };
  } catch {
    return null;
  }
}

export class RealLiveKitService implements LiveKitService {
  private readonly roomService: RoomServiceClient;
  private readonly config: ServerConfig;

  constructor(config: ServerConfig) {
    this.config = config;
    this.roomService = new RoomServiceClient(
      config.livekitUrl,
      config.livekitApiKey,
      config.livekitApiSecret,
    );
  }

  async ensureRoom(fallbackState: RoutingState): Promise<RoutingState> {
    const metadata = JSON.stringify(fallbackState);
    try {
      const rooms = await this.roomService.listRooms([this.config.roomName]);
      if (rooms.length === 0) {
        await this.roomService.createRoom({
          name: this.config.roomName,
          emptyTimeout: ROOM_EMPTY_TIMEOUT_SECS,
          departureTimeout: ROOM_DEPARTURE_TIMEOUT_SECS,
          metadata,
        });
        return fallbackState;
      }

      const existing = parseRoutingStateMetadata(
        rooms[0].metadata,
        this.config.venues,
      );
      if (existing) {
        return existing;
      }

      // Existing room had empty or malformed metadata: initialize it with fallbackState
      await this.roomService.updateRoomMetadata(this.config.roomName, metadata);
      return fallbackState;
    } catch (err) {
      throw new Error(
        `Failed to ensure LiveKit room "${this.config.roomName}": ${
          err instanceof Error ? err.message : String(err)
        }`,
      );
    }
  }

  async updateRoomMetadata(state: RoutingState): Promise<void> {
    const metadata = JSON.stringify(state);
    try {
      const rooms = await this.roomService.listRooms([this.config.roomName]);
      if (rooms.length === 0) {
        await this.roomService.createRoom({
          name: this.config.roomName,
          emptyTimeout: ROOM_EMPTY_TIMEOUT_SECS,
          departureTimeout: ROOM_DEPARTURE_TIMEOUT_SECS,
          metadata,
        });
      } else {
        await this.roomService.updateRoomMetadata(this.config.roomName, metadata);
      }
    } catch (err) {
      throw new Error(
        `Failed to update LiveKit room "${this.config.roomName}": ${
          err instanceof Error ? err.message : String(err)
        }`,
      );
    }
  }

  async createToken(params: LiveKitTokenParams): Promise<string> {
    const token = new AccessToken(
      this.config.livekitApiKey,
      this.config.livekitApiSecret,
      {
        identity: params.identity,
        name: params.name ?? params.identity,
        ttl: TOKEN_TTL,
      },
    );
    token.addGrant({
      roomJoin: true,
      room: this.config.roomName,
      canPublish: params.canPublish,
      canSubscribe: params.canSubscribe,
      canPublishData: params.canPublishData ?? false,
    });
    return token.toJwt();
  }
}
