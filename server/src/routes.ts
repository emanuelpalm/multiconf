import { Hono } from "hono";
import {
  clearSessionCookie,
  clientRateLimitKey,
  getWebSession,
  identityForPrincipal,
  LoginRateLimiter,
  resolvePrincipal,
  SessionRevocationStore,
  setSessionCookie,
  verifyCsrfOrigin,
  verifyPassword,
} from "./auth.js";
import type { RoutingState, ServerConfig } from "./config.js";
import type { LiveKitService } from "./livekit.js";

export interface RouteStateHolder {
  state: RoutingState;
  hydrated?: boolean;
}

export interface ApiRouteOptions {
  revocations?: SessionRevocationStore;
  rateLimiter?: LoginRateLimiter;
}

/**
 * Simple FIFO async mutex to serialize LiveKit room state reads/mutations so
 * concurrent /api/route and /api/token requests can never race or diverge.
 */
function createAsyncMutex() {
  let tail: Promise<void> = Promise.resolve();
  return async function runExclusive<T>(fn: () => Promise<T>): Promise<T> {
    let release!: () => void;
    const next = new Promise<void>((resolve) => {
      release = resolve;
    });
    const prev = tail;
    tail = tail.then(() => next);
    await prev;
    try {
      return await fn();
    } finally {
      release();
    }
  };
}

export function createApiRoutes(
  config: ServerConfig,
  livekit: LiveKitService,
  stateHolder?: RouteStateHolder,
  options?: ApiRouteOptions,
): Hono {
  const api = new Hono();
  const holder: RouteStateHolder = stateHolder ?? {
    state: {
      activeVenue: "none",
      autoMuteReceivingVenue: true,
      updatedAt: Date.now(),
    },
    hydrated: false,
  };
  const revocations = options?.revocations ?? new SessionRevocationStore();
  const rateLimiter = options?.rateLimiter ?? new LoginRateLimiter();
  const withStateLock = createAsyncMutex();

  async function syncFromLiveKitLocked(): Promise<RoutingState> {
    const synced = await livekit.ensureRoom(holder.state);
    holder.state = synced;
    holder.hydrated = true;
    return synced;
  }

  api.get("/health", (c) => {
    return c.json({ ok: true });
  });

  api.post("/auth/login", async (c) => {
    if (!verifyCsrfOrigin(c, config)) {
      return c.json({ error: "Forbidden: invalid origin" }, 403);
    }

    const rateKey = clientRateLimitKey(c);
    const limit = rateLimiter.check(rateKey);
    if (!limit.allowed) {
      c.header("Retry-After", String(limit.retryAfterSec));
      return c.json(
        { error: "Too many login attempts. Please wait and try again." },
        429,
      );
    }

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
      rateLimiter.recordFailure(rateKey);
      return c.json({ error: "Invalid password" }, 401);
    }

    rateLimiter.clear(rateKey);
    await setSessionCookie(c, config, role);
    return c.json({ role });
  });

  api.post("/auth/logout", async (c) => {
    if (!verifyCsrfOrigin(c, config)) {
      return c.json({ error: "Forbidden: invalid origin" }, 403);
    }
    const session = await getWebSession(c, config, revocations);
    if (session) {
      revocations.revoke(session.sid, session.exp);
    }
    clearSessionCookie(c, config);
    return c.json({ ok: true });
  });

  api.get("/auth/me", async (c) => {
    const session = await getWebSession(c, config, revocations);
    if (!session) {
      return c.json({ authenticated: false });
    }
    return c.json({ authenticated: true, role: session.role });
  });

  api.post("/token", async (c) => {
    const hasApiKeyHeader = c.req.header("x-api-key") !== undefined;
    if (!hasApiKeyHeader && !verifyCsrfOrigin(c, config)) {
      return c.json({ error: "Forbidden: invalid origin" }, 403);
    }

    const principal = await resolvePrincipal(c, config, revocations);
    if (!principal) {
      return c.json({ error: "Unauthorized" }, 401);
    }

    const { identity, role, canPublish } = identityForPrincipal(principal);

    try {
      const currentState = await withStateLock(() => syncFromLiveKitLocked());
      const token = await livekit.createToken({
        identity,
        name: identity,
        canPublish,
        canSubscribe: true,
        canPublishData: false,
      });

      return c.json({
        token,
        livekitUrl: config.publicLivekitUrl,
        roomName: config.roomName,
        identity,
        role,
        venues: config.venues,
        state: currentState,
      });
    } catch (err) {
      console.error("[/api/token] Error:", err);
      return c.json(
        config.isProduction
          ? { error: "LiveKit unavailable" }
          : {
              error: "LiveKit unavailable",
              detail: err instanceof Error ? err.message : String(err),
            },
        502,
      );
    }
  });

  api.get("/state", async (c) => {
    const principal = await resolvePrincipal(c, config, revocations);
    if (!principal) {
      return c.json({ error: "Unauthorized" }, 401);
    }
    if (!holder.hydrated) {
      await withStateLock(async () => {
        if (!holder.hydrated) {
          try {
            await syncFromLiveKitLocked();
          } catch {
            // Best-effort hydration on read; serve local state if LiveKit is unreachable
          }
        }
      });
    }
    return c.json(holder.state);
  });

  api.post("/route", async (c) => {
    // Only authenticated web sessions with the orchestrator role may mutate routing state.
    const apiKeyHeader = c.req.header("x-api-key");
    if (apiKeyHeader !== undefined) {
      return c.json({ error: "Forbidden: API key clients cannot mutate routing" }, 403);
    }

    if (!verifyCsrfOrigin(c, config)) {
      return c.json({ error: "Forbidden: invalid origin" }, 403);
    }

    const contentType = c.req.header("content-type")?.toLowerCase() ?? "";
    if (!contentType.includes("application/json")) {
      return c.json({ error: "Content-Type must be application/json" }, 415);
    }

    const session = await getWebSession(c, config, revocations);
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
    }

    if (
      body.autoMuteReceivingVenue !== undefined &&
      typeof body.autoMuteReceivingVenue !== "boolean"
    ) {
      return c.json({ error: "autoMuteReceivingVenue must be a boolean" }, 400);
    }

    try {
      const nextState = await withStateLock(async () => {
        // Hydrate from LiveKit first if we haven't yet so partial updates after
        // a server restart preserve the currently active venue.
        if (!holder.hydrated) {
          await syncFromLiveKitLocked();
        }

        const candidate: RoutingState = {
          activeVenue:
            typeof body.activeVenue === "string"
              ? body.activeVenue
              : holder.state.activeVenue,
          autoMuteReceivingVenue:
            typeof body.autoMuteReceivingVenue === "boolean"
              ? body.autoMuteReceivingVenue
              : holder.state.autoMuteReceivingVenue,
          updatedAt: Date.now(),
        };

        await livekit.updateRoomMetadata(candidate);
        holder.state = candidate;
        holder.hydrated = true;
        return candidate;
      });

      return c.json(nextState);
    } catch (err) {
      console.error("[/api/route] Failed to sync room metadata:", err);
      return c.json(
        config.isProduction
          ? { error: "Failed to update LiveKit room metadata" }
          : {
              error: "Failed to update LiveKit room metadata",
              detail: err instanceof Error ? err.message : String(err),
            },
        502,
      );
    }
  });

  if (!config.isProduction) {
    api.post("/dev/venue-token", async (c) => {
      if (!verifyCsrfOrigin(c, config)) {
        return c.json({ error: "Forbidden: invalid origin" }, 403);
      }

      const session = await getWebSession(c, config, revocations);
      if (!session) {
        return c.json({ error: "Unauthorized" }, 401);
      }

      let body: { venueId?: unknown };
      try {
        body = (await c.req.json()) as { venueId?: unknown };
      } catch {
        return c.json({ error: "Invalid JSON body" }, 400);
      }

      if (typeof body.venueId !== "string" || !config.venues.includes(body.venueId)) {
        return c.json(
          {
            error: `Invalid venueId. Allowed: ${config.venues.join(", ")}`,
          },
          400,
        );
      }

      const venueId = body.venueId;
      try {
        const currentState = await withStateLock(() => syncFromLiveKitLocked());
        const token = await livekit.createToken({
          identity: venueId,
          name: venueId,
          canPublish: true,
          canSubscribe: true,
          canPublishData: false,
        });

        return c.json({
          token,
          livekitUrl: config.publicLivekitUrl,
          roomName: config.roomName,
          identity: venueId,
          role: "venue",
          venues: config.venues,
          state: currentState,
        });
      } catch (err) {
        console.error("[/api/dev/venue-token] Error:", err);
        return c.json(
          {
            error: "LiveKit unavailable",
            detail: err instanceof Error ? err.message : String(err),
          },
          502,
        );
      }
    });
  }

  return api;
}
