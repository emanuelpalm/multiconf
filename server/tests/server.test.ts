import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { describe, expect, it, vi } from "vitest";
import { LoginRateLimiter } from "../src/auth.js";
import { loadConfig, type RoutingState, type ServerConfig } from "../src/config.js";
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
    cookieSecret: "test-cookie-secret-1234567890123456",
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

function makeMockLiveKit(initialRoomState: RoutingState | null = null): LiveKitService & {
  roomState: RoutingState | null;
  lastEnsureState: RoutingState | null;
  lastMetadataState: RoutingState | null;
  lastTokenParams: LiveKitTokenParams | null;
} {
  return {
    roomState: initialRoomState,
    lastEnsureState: null,
    lastMetadataState: null,
    lastTokenParams: null,
    async ensureRoom(fallbackState: RoutingState) {
      this.lastEnsureState = fallbackState;
      if (this.roomState) {
        return this.roomState;
      }
      this.roomState = fallbackState;
      return fallbackState;
    },
    async updateRoomMetadata(state: RoutingState) {
      this.lastMetadataState = state;
      this.roomState = state;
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

  it("handles login, /me, logout, and server-side session revocation", async () => {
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

    // Logout clears cookie AND revokes session server-side
    const logout = await app.request("/api/auth/logout", {
      method: "POST",
      headers: { cookie: orchCookie },
    });
    expect(logout.status).toBe(200);
    expect(logout.headers.get("set-cookie")).toContain("Max-Age=0");

    // Replaying the revoked cookie is rejected
    const meAfterLogout = await app.request("/api/auth/me", {
      headers: { cookie: orchCookie },
    });
    expect(await meAfterLogout.json()).toEqual({ authenticated: false });
  });

  it("rate-limits repeated failed logins", async () => {
    const app = createApp(makeTestConfig(), makeMockLiveKit(), undefined, {
      rateLimiter: new LoginRateLimiter(3, 60_000),
    });

    for (let i = 0; i < 3; i++) {
      const res = await app.request("/api/auth/login", {
        method: "POST",
        headers: {
          "content-type": "application/json",
          "x-forwarded-for": "203.0.113.10",
        },
        body: JSON.stringify({ password: "wrong" }),
      });
      expect(res.status).toBe(401);
    }

    const blocked = await app.request("/api/auth/login", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        "x-forwarded-for": "203.0.113.10",
      },
      body: JSON.stringify({ password: "orch-secret" }),
    });
    expect(blocked.status).toBe(429);
    expect(blocked.headers.get("retry-after")).toBeTruthy();
  });

  it("issues least-privilege LiveKit tokens for venues, obs-bridge, orchestrator, and viewer", async () => {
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

    // Venue A API key gets canPublish: true, canPublishData: false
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
    expect(lk.lastTokenParams?.canPublishData).toBe(false);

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
    expect(lk.lastTokenParams?.canPublishData).toBe(false);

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
    expect(lk.lastTokenParams?.canPublishData).toBe(false);
  });

  it("preserves live LiveKit room metadata across server restarts", async () => {
    const liveState: RoutingState = {
      activeVenue: "venue-b",
      autoMuteReceivingVenue: true,
      updatedAt: 999999,
    };
    const lk = makeMockLiveKit(liveState);
    const updateSpy = vi.spyOn(lk, "updateRoomMetadata");
    // Brand-new server instance (simulating process restart)
    const app = createApp(makeTestConfig(), lk);

    // Reconnecting venue client fetches token -> must NOT clobber activeVenue to "none"
    const tokenRes = await app.request("/api/token", {
      method: "POST",
      headers: { "x-api-key": "key-venue-a" },
    });
    expect(tokenRes.status).toBe(200);
    const tokenBody = (await tokenRes.json()) as { state: RoutingState };
    expect(tokenBody.state).toEqual(liveState);
    expect(updateSpy).not.toHaveBeenCalled();

    // Partial route mutation after restart preserves activeVenue
    const orchCookie = extractCookie(
      await app.request("/api/auth/login", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ password: "orch-secret" }),
      }),
    );
    const patchRes = await app.request("/api/route", {
      method: "POST",
      headers: { "content-type": "application/json", cookie: orchCookie },
      body: JSON.stringify({ autoMuteReceivingVenue: false }),
    });
    expect(patchRes.status).toBe(200);
    const patched = (await patchRes.json()) as RoutingState;
    expect(patched.activeVenue).toBe("venue-b");
    expect(patched.autoMuteReceivingVenue).toBe(false);
  });

  it("serializes concurrent POST /api/route mutations without lost updates", async () => {
    const lk = makeMockLiveKit();
    let callCount = 0;
    lk.updateRoomMetadata = async (state: RoutingState) => {
      callCount += 1;
      const delay = callCount === 1 ? 40 : 5;
      await new Promise((r) => setTimeout(r, delay));
      lk.lastMetadataState = state;
      lk.roomState = state;
    };

    const app = createApp(makeTestConfig(), lk);
    const orchCookie = extractCookie(
      await app.request("/api/auth/login", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ password: "orch-secret" }),
      }),
    );

    const [r1, r2] = await Promise.all([
      app.request("/api/route", {
        method: "POST",
        headers: { "content-type": "application/json", cookie: orchCookie },
        body: JSON.stringify({ activeVenue: "venue-a" }),
      }),
      app.request("/api/route", {
        method: "POST",
        headers: { "content-type": "application/json", cookie: orchCookie },
        body: JSON.stringify({ autoMuteReceivingVenue: false }),
      }),
    ]);

    expect(r1.status).toBe(200);
    expect(r2.status).toBe(200);
    // Second serialized update sees the first update's activeVenue
    expect(lk.roomState?.activeVenue).toBe("venue-a");
    expect(lk.roomState?.autoMuteReceivingVenue).toBe(false);
  });

  it("enforces orchestrator-only auth, CSRF origin, Content-Type, and venue validation on POST /api/route", async () => {
    const lk = makeMockLiveKit();
    const updateSpy = vi.spyOn(lk, "updateRoomMetadata");
    const app = createApp(
      makeTestConfig({ appOrigin: "https://app.example.com" }),
      lk,
    );

    // Login viewer & orchestrator
    const viewCookie = extractCookie(
      await app.request("/api/auth/login", {
        method: "POST",
        headers: {
          "content-type": "application/json",
          origin: "https://app.example.com",
        },
        body: JSON.stringify({ password: "view-secret" }),
      }),
    );
    const orchCookie = extractCookie(
      await app.request("/api/auth/login", {
        method: "POST",
        headers: {
          "content-type": "application/json",
          origin: "https://app.example.com",
        },
        body: JSON.stringify({ password: "orch-secret" }),
      }),
    );

    // Cross-origin / sibling-subdomain CSRF blocked -> 403
    expect(
      (
        await app.request("/api/route", {
          method: "POST",
          headers: {
            "content-type": "application/json",
            origin: "https://evil.example.com",
            cookie: orchCookie,
          },
          body: JSON.stringify({ activeVenue: "venue-a" }),
        })
      ).status,
    ).toBe(403);

    expect(
      (
        await app.request("/api/route", {
          method: "POST",
          headers: {
            "content-type": "application/json",
            "sec-fetch-site": "same-site",
            cookie: orchCookie,
          },
          body: JSON.stringify({ activeVenue: "venue-a" }),
        })
      ).status,
    ).toBe(403);

    // Non-JSON Content-Type rejected -> 415
    expect(
      (
        await app.request("/api/route", {
          method: "POST",
          headers: {
            "content-type": "text/plain",
            origin: "https://app.example.com",
            cookie: orchCookie,
          },
          body: JSON.stringify({ activeVenue: "venue-a" }),
        })
      ).status,
    ).toBe(415);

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
          headers: {
            "content-type": "application/json",
            origin: "https://app.example.com",
            cookie: viewCookie,
          },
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
          headers: {
            "content-type": "application/json",
            origin: "https://app.example.com",
            cookie: orchCookie,
          },
          body: JSON.stringify({ activeVenue: "venue-z" }),
        })
      ).status,
    ).toBe(400);

    // Orchestrator with invalid autoMuteReceivingVenue -> 400
    expect(
      (
        await app.request("/api/route", {
          method: "POST",
          headers: {
            "content-type": "application/json",
            origin: "https://app.example.com",
            cookie: orchCookie,
          },
          body: JSON.stringify({ autoMuteReceivingVenue: "yes" }),
        })
      ).status,
    ).toBe(400);

    // Orchestrator valid route change -> 200 and updates LiveKit metadata
    const res = await app.request("/api/route", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        origin: "https://app.example.com",
        cookie: orchCookie,
      },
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
      headers: {
        "content-type": "application/json",
        origin: "https://app.example.com",
        cookie: orchCookie,
      },
      body: JSON.stringify({ activeVenue: "none" }),
    });
    expect(standby.status).toBe(200);
    const standbyState = (await standby.json()) as RoutingState;
    expect(standbyState.activeVenue).toBe("none");
    expect(standbyState.autoMuteReceivingVenue).toBe(false);
  });

  it("returns JSON 404 for unknown /api/* paths even when SPA dist exists", async () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "conf-spa-"));
    try {
      fs.writeFileSync(path.join(tmpDir, "index.html"), "<html>SPA</html>");
      const app = createApp(makeTestConfig({ webDistDir: tmpDir }), makeMockLiveKit());

      const unknownApi = await app.request("/api/does-not-exist");
      expect(unknownApi.status).toBe(404);
      expect(await unknownApi.json()).toEqual({ error: "Not found" });

      const rootApi = await app.request("/api");
      expect(rootApi.status).toBe(404);

      const spaFallback = await app.request("/dashboard");
      expect(spaFallback.status).toBe(200);
      expect(await spaFallback.text()).toContain("SPA");
    } finally {
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  it("validates production config thoroughly", () => {
    const baseProdEnv: NodeJS.ProcessEnv = {
      NODE_ENV: "production",
      PORT: "3000",
      VENUES: "venue-a,venue-b",
      LIVEKIT_API_KEY: "prod-lk-key",
      LIVEKIT_API_SECRET: "a".repeat(32),
      COOKIE_SECRET: "b".repeat(32),
      ORCHESTRATOR_PASS: "strong-orch-pass",
      VIEWER_PASS: "strong-view-pass",
      VENUE_A_KEY: "prod-venue-a-key",
      VENUE_B_KEY: "prod-venue-b-key",
      OBS_KEY: "prod-obs-key",
    };

    expect(() => loadConfig(baseProdEnv)).not.toThrow();
    expect(() =>
      loadConfig({ ...baseProdEnv, VENUE_B_KEY: "" }),
    ).toThrow(/VENUE_B_KEY/);
    expect(() =>
      loadConfig({ ...baseProdEnv, VIEWER_PASS: baseProdEnv.ORCHESTRATOR_PASS }),
    ).toThrow(/distinct/);
    expect(() =>
      loadConfig({ ...baseProdEnv, COOKIE_SECRET: "change-me-still-default-secret-value" }),
    ).toThrow(/change-me/);
    expect(() =>
      loadConfig({ ...baseProdEnv, PORT: "not-a-port" }),
    ).toThrow(/Invalid PORT/);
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

  it("exposes POST /api/dev/venue-token only in non-production mode", async () => {
    const devLk = makeMockLiveKit();
    const devApp = createApp(makeTestConfig({ isProduction: false }), devLk);

    // Unauthenticated rejected
    const unauthRes = await devApp.request("/api/dev/venue-token", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ venueId: "venue-a" }),
    });
    expect(unauthRes.status).toBe(401);

    const cookie = extractCookie(
      await devApp.request("/api/auth/login", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ password: "orch-secret" }),
      }),
    );

    // Invalid venue rejected
    const badVenueRes = await devApp.request("/api/dev/venue-token", {
      method: "POST",
      headers: { "content-type": "application/json", cookie },
      body: JSON.stringify({ venueId: "venue-z" }),
    });
    expect(badVenueRes.status).toBe(400);

    // Valid venue issues publish-capable venue token
    const okRes = await devApp.request("/api/dev/venue-token", {
      method: "POST",
      headers: { "content-type": "application/json", cookie },
      body: JSON.stringify({ venueId: "venue-b" }),
    });
    expect(okRes.status).toBe(200);
    const body = (await okRes.json()) as Record<string, unknown>;
    expect(body.identity).toBe("venue-b");
    expect(body.role).toBe("venue");
    expect(devLk.lastTokenParams?.canPublish).toBe(true);
    expect(devLk.lastTokenParams?.canPublishData).toBe(false);

    // Disabled completely (404) in production
    const prodApp = createApp(makeTestConfig({ isProduction: true }), makeMockLiveKit());
    const prodRes = await prodApp.request("/api/dev/venue-token", {
      method: "POST",
      headers: { "content-type": "application/json", cookie },
      body: JSON.stringify({ venueId: "venue-a" }),
    });
    expect(prodRes.status).toBe(404);
  });
});
