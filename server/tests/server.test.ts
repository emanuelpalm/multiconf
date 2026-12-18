import { describe, expect, it, vi } from "vitest";
import type { RoutingState, ServerConfig } from "../src/config.js";
import { createApp } from "../src/index.js";
import type { LiveKitService, LiveKitTokenParams } from "../src/livekit.js";

function makeTestConfig(overrides: Partial<ServerConfig> = {}): ServerConfig {
  return {
    host: "127.0.0.1",
    port: 0,
    isProduction: false,
    roomName: "conference-main",
    venues: ["venue-a", "venue-b"],
    livekitUrl: "http://127.0.0.1:7880",
    publicLivekitUrl: "wss://lk.example.com",
    livekitApiKey: "devkey",
    livekitApiSecret: "secret",
    cookieSecret: "test-cookie-secret-1234567890",
    orchestratorPass: "orch-secret",
    viewerPass: "view-secret",
    venueKeys: new Map([
      ["venue-a", "key-venue-a"],
      ["venue-b", "key-venue-b"],
    ]),
    obsKey: "key-obs",
    webDistDir: "/nonexistent-dist-dir",
    ...overrides,
  };
}

function makeMockLiveKit(): LiveKitService & {
  lastEnsureState: RoutingState | null;
  lastMetadataState: RoutingState | null;
  lastTokenParams: LiveKitTokenParams | null;
} {
  return {
    lastEnsureState: null,
    lastMetadataState: null,
    lastTokenParams: null,
    async ensureRoom(state: RoutingState) {
      this.lastEnsureState = state;
    },
    async updateRoomMetadata(state: RoutingState) {
      this.lastMetadataState = state;
    },
    async createToken(params: LiveKitTokenParams) {
      this.lastTokenParams = params;
      return `mock-jwt-${params.identity}`;
    },
  };
}

function extractCookie(res: Response): string {
  const raw = res.headers.get("set-cookie");
  if (!raw) return "";
  return raw.split(";")[0];
}

describe("conf-bridge control server", () => {
  it("GET /api/health returns ok", async () => {
    const app = createApp(makeTestConfig(), makeMockLiveKit());
    const res = await app.request("/api/health");
    expect(res.status).toBe(200);
    expect(await res.json()).toEqual({ ok: true });
  });

  it("handles login, /me, and logout for orchestrator and viewer", async () => {
    const app = createApp(makeTestConfig(), makeMockLiveKit());

    // Unauthenticated /me
    const meBefore = await app.request("/api/auth/me");
    expect(meBefore.status).toBe(200);
    expect(await meBefore.json()).toEqual({ authenticated: false });

    // Wrong password
    const badLogin = await app.request("/api/auth/login", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ password: "wrong" }),
    });
    expect(badLogin.status).toBe(401);

    // Orchestrator login
    const orchLogin = await app.request("/api/auth/login", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ password: "orch-secret" }),
    });
    expect(orchLogin.status).toBe(200);
    expect(await orchLogin.json()).toEqual({ role: "orchestrator" });
    const orchCookie = extractCookie(orchLogin);
    expect(orchCookie).toContain("conf_session=");

    const meOrch = await app.request("/api/auth/me", {
      headers: { cookie: orchCookie },
    });
    expect(await meOrch.json()).toEqual({ authenticated: true, role: "orchestrator" });

    // Tampered cookie is rejected
    const meTampered = await app.request("/api/auth/me", {
      headers: { cookie: orchCookie + "tamper" },
    });
    expect(await meTampered.json()).toEqual({ authenticated: false });

    // Logout clears cookie
    const logout = await app.request("/api/auth/logout", {
      method: "POST",
      headers: { cookie: orchCookie },
    });
    expect(logout.status).toBe(200);
    expect(logout.headers.get("set-cookie")).toContain("Max-Age=0");
  });

  it("issues scoped LiveKit tokens for venues, obs-bridge, orchestrator, and viewer", async () => {
    const lk = makeMockLiveKit();
    const app = createApp(makeTestConfig(), lk);

    // Unauthenticated denied
    const unauth = await app.request("/api/token", { method: "POST" });
    expect(unauth.status).toBe(401);

    // Invalid API key denied
    const badKey = await app.request("/api/token", {
      method: "POST",
      headers: { "x-api-key": "nope" },
    });
    expect(badKey.status).toBe(401);

    // Venue A API key gets canPublish: true
    const venueARes = await app.request("/api/token", {
      method: "POST",
      headers: { "x-api-key": "key-venue-a" },
    });
    expect(venueARes.status).toBe(200);
    const venueABody = (await venueARes.json()) as Record<string, unknown>;
    expect(venueABody.identity).toBe("venue-a");
    expect(venueABody.role).toBe("venue");
    expect(venueABody.livekitUrl).toBe("wss://lk.example.com");
    expect(venueABody.roomName).toBe("conference-main");
    expect(venueABody.venues).toEqual(["venue-a", "venue-b"]);
    expect(lk.lastTokenParams?.canPublish).toBe(true);
    expect(lk.lastTokenParams?.canSubscribe).toBe(true);

    // OBS Bridge API key gets canPublish: false
    const obsRes = await app.request("/api/token", {
      method: "POST",
      headers: { "x-api-key": "key-obs" },
    });
    expect(obsRes.status).toBe(200);
    const obsBody = (await obsRes.json()) as Record<string, unknown>;
    expect(String(obsBody.identity)).toMatch(/^obs-bridge-[a-f0-9]{6}$/);
    expect(obsBody.role).toBe("obs-bridge");
    expect(lk.lastTokenParams?.canPublish).toBe(false);
    expect(lk.lastTokenParams?.canSubscribe).toBe(true);

    // Viewer session gets canPublish: false
    const viewLogin = await app.request("/api/auth/login", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ password: "view-secret" }),
    });
    const viewCookie = extractCookie(viewLogin);
    const viewTokenRes = await app.request("/api/token", {
      method: "POST",
      headers: { cookie: viewCookie },
    });
    expect(viewTokenRes.status).toBe(200);
    const viewBody = (await viewTokenRes.json()) as Record<string, unknown>;
    expect(String(viewBody.identity)).toMatch(/^view-[a-f0-9]{6}$/);
    expect(viewBody.role).toBe("viewer");
    expect(lk.lastTokenParams?.canPublish).toBe(false);
  });

  it("enforces orchestrator-only authorization and venue validation on POST /api/route", async () => {
    const lk = makeMockLiveKit();
    const updateSpy = vi.spyOn(lk, "updateRoomMetadata");
    const app = createApp(makeTestConfig(), lk);

    // Login viewer & orchestrator
    const viewCookie = extractCookie(
      await app.request("/api/auth/login", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ password: "view-secret" }),
      }),
    );
    const orchCookie = extractCookie(
      await app.request("/api/auth/login", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ password: "orch-secret" }),
      }),
    );

    // Unauthenticated -> 401
    expect(
      (
        await app.request("/api/route", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ activeVenue: "venue-a" }),
        })
      ).status,
    ).toBe(401);

    // Viewer -> 403
    expect(
      (
        await app.request("/api/route", {
          method: "POST",
          headers: { "content-type": "application/json", cookie: viewCookie },
          body: JSON.stringify({ activeVenue: "venue-a" }),
        })
      ).status,
    ).toBe(403);

    // Venue API key -> 403
    expect(
      (
        await app.request("/api/route", {
          method: "POST",
          headers: { "content-type": "application/json", "x-api-key": "key-venue-a" },
          body: JSON.stringify({ activeVenue: "venue-a" }),
        })
      ).status,
    ).toBe(403);

    // Orchestrator with invalid venue -> 400
    expect(
      (
        await app.request("/api/route", {
          method: "POST",
          headers: { "content-type": "application/json", cookie: orchCookie },
          body: JSON.stringify({ activeVenue: "venue-z" }),
        })
      ).status,
    ).toBe(400);

    // Orchestrator with invalid autoMuteReceivingVenue -> 400
    expect(
      (
        await app.request("/api/route", {
          method: "POST",
          headers: { "content-type": "application/json", cookie: orchCookie },
          body: JSON.stringify({ autoMuteReceivingVenue: "yes" }),
        })
      ).status,
    ).toBe(400);

    // Orchestrator valid route change -> 200 and updates LiveKit metadata
    const res = await app.request("/api/route", {
      method: "POST",
      headers: { "content-type": "application/json", cookie: orchCookie },
      body: JSON.stringify({ activeVenue: "venue-a", autoMuteReceivingVenue: false }),
    });
    expect(res.status).toBe(200);
    const updated = (await res.json()) as RoutingState;
    expect(updated.activeVenue).toBe("venue-a");
    expect(updated.autoMuteReceivingVenue).toBe(false);
    expect(typeof updated.updatedAt).toBe("number");
    expect(updateSpy).toHaveBeenCalledTimes(1);
    expect(lk.lastMetadataState).toEqual(updated);

    // GET /api/state works for venue API key & viewer cookie
    const stateRes = await app.request("/api/state", {
      headers: { "x-api-key": "key-venue-b" },
    });
    expect(stateRes.status).toBe(200);
    expect(await stateRes.json()).toEqual(updated);

    // Standby reset
    const standby = await app.request("/api/route", {
      method: "POST",
      headers: { "content-type": "application/json", cookie: orchCookie },
      body: JSON.stringify({ activeVenue: "none" }),
    });
    expect(standby.status).toBe(200);
    const standbyState = (await standby.json()) as RoutingState;
    expect(standbyState.activeVenue).toBe("none");
    expect(standbyState.autoMuteReceivingVenue).toBe(false);
  });

  it("supports N-venue configured lists", async () => {
    const lk = makeMockLiveKit();
    const cfg = makeTestConfig({
      venues: ["hall-a", "hall-b", "hall-c"],
      venueKeys: new Map([
        ["hall-a", "ka"],
        ["hall-b", "kb"],
        ["hall-c", "kc"],
      ]),
    });
    const app = createApp(cfg, lk);
    const orchCookie = extractCookie(
      await app.request("/api/auth/login", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ password: "orch-secret" }),
      }),
    );

    const okRes = await app.request("/api/route", {
      method: "POST",
      headers: { "content-type": "application/json", cookie: orchCookie },
      body: JSON.stringify({ activeVenue: "hall-c" }),
    });
    expect(okRes.status).toBe(200);
    expect(((await okRes.json()) as RoutingState).activeVenue).toBe("hall-c");
  });
});
