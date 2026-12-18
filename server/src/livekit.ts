import { AccessToken, RoomServiceClient } from "livekit-server-sdk";
import type { RoutingState, ServerConfig } from "./config.js";

export interface LiveKitTokenParams {
  identity: string;
  name?: string;
  canPublish: boolean;
  canSubscribe: boolean;
}

export interface LiveKitService {
  ensureRoom(state: RoutingState): Promise<void>;
  updateRoomMetadata(state: RoutingState): Promise<void>;
  createToken(params: LiveKitTokenParams): Promise<string>;
}

const TOKEN_TTL = "12h";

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

  async ensureRoom(state: RoutingState): Promise<void> {
    const metadata = JSON.stringify(state);
    try {
      const rooms = await this.roomService.listRooms([this.config.roomName]);
      if (rooms.length === 0) {
        await this.roomService.createRoom({
          name: this.config.roomName,
          emptyTimeout: 0, // Keep conference room persistent
          metadata,
        });
      } else if (rooms[0].metadata !== metadata) {
        // Keep LiveKit metadata synced with server's authoritative state
        await this.roomService.updateRoomMetadata(this.config.roomName, metadata);
      }
    } catch (err) {
      // Log and surface clearly so callers know LiveKit is unreachable
      throw new Error(
        `Failed to ensure LiveKit room "${this.config.roomName}": ${
          err instanceof Error ? err.message : String(err)
        }`,
      );
    }
  }

  async updateRoomMetadata(state: RoutingState): Promise<void> {
    await this.ensureRoom(state);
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
      canPublishData: true,
    });
    return token.toJwt();
  }
}
