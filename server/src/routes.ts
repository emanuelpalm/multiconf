import { Hono } from "hono";
import {
  clearSessionCookie,
  getWebSession,
  identityForPrincipal,
  resolvePrincipal,
  setSessionCookie,
  verifyPassword,
} from "./auth.js";
import type { RoutingState, ServerConfig } from "./config.js";
import type { LiveKitService } from "./livekit.js";

export interface RouteStateHolder {
  state: RoutingState;
}

export function createApiRoutes(
  config: ServerConfig,
  livekit: LiveKitService,
  stateHolder?: RouteStateHolder,
): Hono {
  const api = new Hono();
  const holder: RouteStateHolder = stateHolder ?? {
    state: {
      activeVenue: "none",
      autoMuteReceivingVenue: true,
      updatedAt: Date.now(),
    },
  };

  api.get("/health", (c) => {
    return c.json({ ok: true });
  });

  api.post("/auth/login", async (c) => {
    let body: { password?: unknown };
    try {
      body = (await c.req.json()) as { password?: unknown };
    } catch {
      return c.json({ error: "Invalid JSON body" }, 400);
    }

    if (typeof body.password !== "string") {
      return c.json({ error: "Password is required" }, 400);
    }

    const role = verifyPassword(config, body.password);
    if (!role) {
      return c.json({ error: "Invalid password" }, 401);
    }

    await setSessionCookie(c, config, role);
    return c.json({ role });
  });

  api.post("/auth/logout", (c) => {
    clearSessionCookie(c, config);
    return c.json({ ok: true });
  });

  api.get("/auth/me", async (c) => {
    const session = await getWebSession(c, config);
    if (!session) {
      return c.json({ authenticated: false });
    }
    return c.json({ authenticated: true, role: session.role });
  });

  api.post("/token", async (c) => {
    const principal = await resolvePrincipal(c, config);
    if (!principal) {
      return c.json({ error: "Unauthorized" }, 401);
    }

    const { identity, role, canPublish } = identityForPrincipal(principal);

    try {
      await livekit.ensureRoom(holder.state);
      const token = await livekit.createToken({
        identity,
        name: identity,
        canPublish,
        canSubscribe: true,
      });

      return c.json({
        token,
        livekitUrl: config.publicLivekitUrl,
        roomName: config.roomName,
        identity,
        role,
        venues: config.venues,
        state: holder.state,
      });
    } catch (err) {
      console.error("[/api/token] Error:", err);
      return c.json(
        {
          error: "LiveKit unavailable",
          detail: err instanceof Error ? err.message : String(err),
        },
        502,
      );
    }
  });

  api.get("/state", async (c) => {
    const principal = await resolvePrincipal(c, config);
    if (!principal) {
      return c.json({ error: "Unauthorized" }, 401);
    }
    return c.json(holder.state);
  });

  api.post("/route", async (c) => {
    // Only authenticated web sessions with the orchestrator role may mutate routing state.
    const apiKeyHeader = c.req.header("x-api-key");
    if (apiKeyHeader !== undefined) {
      return c.json({ error: "Forbidden: API key clients cannot mutate routing" }, 403);
    }

    const session = await getWebSession(c, config);
    if (!session) {
      return c.json({ error: "Unauthorized" }, 401);
    }
    if (session.role !== "orchestrator") {
      return c.json({ error: "Forbidden: orchestrator role required" }, 403);
    }

    let body: { activeVenue?: unknown; autoMuteReceivingVenue?: unknown };
    try {
      body = (await c.req.json()) as {
        activeVenue?: unknown;
        autoMuteReceivingVenue?: unknown;
      };
    } catch {
      return c.json({ error: "Invalid JSON body" }, 400);
    }

    let nextActiveVenue = holder.state.activeVenue;
    let nextAutoMute = holder.state.autoMuteReceivingVenue;

    if (body.activeVenue !== undefined) {
      if (typeof body.activeVenue !== "string") {
        return c.json({ error: "activeVenue must be a string" }, 400);
      }
      if (body.activeVenue !== "none" && !config.venues.includes(body.activeVenue)) {
        return c.json(
          {
            error: `Invalid activeVenue "${body.activeVenue}". Allowed: none, ${config.venues.join(", ")}`,
          },
          400,
        );
      }
      nextActiveVenue = body.activeVenue;
    }

    if (body.autoMuteReceivingVenue !== undefined) {
      if (typeof body.autoMuteReceivingVenue !== "boolean") {
        return c.json({ error: "autoMuteReceivingVenue must be a boolean" }, 400);
      }
      nextAutoMute = body.autoMuteReceivingVenue;
    }

    const nextState: RoutingState = {
      activeVenue: nextActiveVenue,
      autoMuteReceivingVenue: nextAutoMute,
      updatedAt: Date.now(),
    };

    try {
      await livekit.updateRoomMetadata(nextState);
    } catch (err) {
      console.error("[/api/route] Failed to sync room metadata:", err);
      return c.json(
        {
          error: "Failed to update LiveKit room metadata",
          detail: err instanceof Error ? err.message : String(err),
        },
        502,
      );
    }

    holder.state = nextState;
    return c.json(nextState);
  });

  return api;
}
