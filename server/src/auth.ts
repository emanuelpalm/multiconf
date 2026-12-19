import crypto from "node:crypto";
import type { Context } from "hono";
import { deleteCookie, getSignedCookie, setSignedCookie } from "hono/cookie";
import type { AnyRole, ServerConfig, WebRole } from "./config.js";

export const SESSION_COOKIE_NAME = "conf_session";
export const SESSION_MAX_AGE_SECONDS = 60 * 60 * 24; // 24 hours

export interface SessionIdentity {
  role: WebRole;
  sid: string;
  exp: number;
}

export type AuthPrincipal =
  | { kind: "web"; role: WebRole; sid: string }
  | { kind: "venue"; role: "venue"; venueId: string }
  | { kind: "obs-bridge"; role: "obs-bridge" };

/**
 * In-memory store of revoked session IDs (maps sid -> expiry epoch ms) so
 * logging out invalidates cookies server-side until their expiration.
 */
export class SessionRevocationStore {
  private readonly revoked = new Map<string, number>();

  revoke(sid: string, expMs: number, now: number = Date.now()): void {
    this.prune(now);
    if (expMs > now) {
      this.revoked.set(sid, expMs);
    }
  }

  isRevoked(sid: string, now: number = Date.now()): boolean {
    const exp = this.revoked.get(sid);
    if (exp === undefined) return false;
    if (exp <= now) {
      this.revoked.delete(sid);
      return false;
    }
    return true;
  }

  private prune(now: number): void {
    if (this.revoked.size < 256) return;
    for (const [sid, exp] of this.revoked.entries()) {
      if (exp <= now) this.revoked.delete(sid);
    }
  }
}

/**
 * Sliding-window login failure rate limiter to thwart brute-force attacks.
 */
export class LoginRateLimiter {
  private readonly buckets = new Map<string, number[]>();
  private readonly maxFailures: number;
  private readonly windowMs: number;

  constructor(maxFailures = 10, windowMs = 60_000) {
    this.maxFailures = maxFailures;
    this.windowMs = windowMs;
  }

  check(key: string, now: number = Date.now()): { allowed: boolean; retryAfterSec: number } {
    const timestamps = this.pruneKey(key, now);
    if (timestamps.length >= this.maxFailures) {
      const oldest = timestamps[0];
      const retryAfterSec = Math.max(1, Math.ceil((oldest + this.windowMs - now) / 1000));
      return { allowed: false, retryAfterSec };
    }
    return { allowed: true, retryAfterSec: 0 };
  }

  recordFailure(key: string, now: number = Date.now()): void {
    const timestamps = this.pruneKey(key, now);
    timestamps.push(now);
    this.buckets.set(key, timestamps);
    if (this.buckets.size > 1024) {
      for (const k of this.buckets.keys()) {
        if (this.pruneKey(k, now).length === 0) {
          this.buckets.delete(k);
        }
      }
    }
  }

  clear(key: string): void {
    this.buckets.delete(key);
  }

  private pruneKey(key: string, now: number): number[] {
    const cutoff = now - this.windowMs;
    const existing = this.buckets.get(key) ?? [];
    const kept = existing.filter((t) => t > cutoff);
    if (kept.length === 0) {
      this.buckets.delete(key);
    } else {
      this.buckets.set(key, kept);
    }
    return kept;
  }
}

/**
 * Constant-time string comparison via SHA-256 digests so differing lengths
 * never leak timing information.
 */
export function constantTimeEqual(a: string, b: string): boolean {
  const hashA = crypto.createHash("sha256").update(a, "utf8").digest();
  const hashB = crypto.createHash("sha256").update(b, "utf8").digest();
  return crypto.timingSafeEqual(hashA, hashB);
}

export function verifyPassword(config: ServerConfig, password: string): WebRole | null {
  if (!password) return null;
  const isOrch = constantTimeEqual(password, config.orchestratorPass);
  const isViewer = constantTimeEqual(password, config.viewerPass);
  if (isOrch) return "orchestrator";
  if (isViewer) return "viewer";
  return null;
}

export async function setSessionCookie(
  c: Context,
  config: ServerConfig,
  role: WebRole,
  now: number = Date.now(),
): Promise<SessionIdentity> {
  const identity: SessionIdentity = {
    role,
    sid: crypto.randomBytes(16).toString("hex"),
    exp: now + SESSION_MAX_AGE_SECONDS * 1000,
  };
  const payload = JSON.stringify(identity);
  await setSignedCookie(c, SESSION_COOKIE_NAME, payload, config.cookieSecret, {
    httpOnly: true,
    sameSite: "Lax",
    secure: config.isProduction,
    path: "/",
    maxAge: SESSION_MAX_AGE_SECONDS,
  });
  return identity;
}

export function clearSessionCookie(c: Context, config: ServerConfig): void {
  deleteCookie(c, SESSION_COOKIE_NAME, {
    httpOnly: true,
    sameSite: "Lax",
    secure: config.isProduction,
    path: "/",
  });
}

export async function getWebSession(
  c: Context,
  config: ServerConfig,
  revocations?: SessionRevocationStore,
  now: number = Date.now(),
): Promise<SessionIdentity | null> {
  const raw = await getSignedCookie(c, config.cookieSecret, SESSION_COOKIE_NAME);
  if (!raw || typeof raw !== "string") return null;
  try {
    const parsed = JSON.parse(raw) as Partial<SessionIdentity>;
    if (
      (parsed.role === "orchestrator" || parsed.role === "viewer") &&
      typeof parsed.sid === "string" &&
      parsed.sid.length > 0 &&
      typeof parsed.exp === "number" &&
      Number.isFinite(parsed.exp) &&
      parsed.exp > now
    ) {
      if (revocations?.isRevoked(parsed.sid, now)) {
        return null;
      }
      return { role: parsed.role, sid: parsed.sid, exp: parsed.exp };
    }
    return null;
  } catch {
    return null;
  }
}

/**
 * Verifies Origin / Sec-Fetch-Site headers on cookie-authenticated state-mutating
 * endpoints to defend against same-site subdomain and cross-site CSRF.
 */
export function verifyCsrfOrigin(c: Context, config: ServerConfig): boolean {
  const secFetchSite = c.req.header("sec-fetch-site")?.trim().toLowerCase();
  if (secFetchSite && secFetchSite !== "same-origin" && secFetchSite !== "none") {
    return false;
  }

  const origin = c.req.header("origin")?.trim();
  if (!origin) {
    return true;
  }

  if (config.appOrigin) {
    return origin.toLowerCase() === config.appOrigin.replace(/\/+$/, "").toLowerCase();
  }

  const host = c.req.header("x-forwarded-host")?.trim() || c.req.header("host")?.trim();
  if (host) {
    const proto =
      c.req.header("x-forwarded-proto")?.split(",")[0]?.trim() ||
      (config.isProduction ? "https" : new URL(c.req.url).protocol.replace(/:$/, ""));
    const expected = `${proto}://${host}`.toLowerCase();
    return origin.toLowerCase() === expected;
  }

  try {
    return origin.toLowerCase() === new URL(c.req.url).origin.toLowerCase();
  } catch {
    return false;
  }
}

export function clientRateLimitKey(c: Context): string {
  const forwarded = c.req.header("x-forwarded-for")?.split(",")[0]?.trim();
  if (forwarded) return forwarded;
  const realIp = c.req.header("x-real-ip")?.trim();
  if (realIp) return realIp;
  return "global";
}

export function authenticateApiKey(
  config: ServerConfig,
  apiKey: string | undefined,
): Exclude<AuthPrincipal, { kind: "web" }> | null {
  if (!apiKey || apiKey.trim().length === 0) return null;
  const candidate = apiKey.trim();

  // Check all configured venue keys without early exit
  let matchedVenue: string | null = null;
  for (const [venueId, expectedKey] of config.venueKeys.entries()) {
    if (constantTimeEqual(candidate, expectedKey)) {
      matchedVenue = venueId;
    }
  }
  const matchedObs =
    config.obsKey.length > 0 && constantTimeEqual(candidate, config.obsKey);

  if (matchedVenue) {
    return { kind: "venue", role: "venue", venueId: matchedVenue };
  }
  if (matchedObs) {
    return { kind: "obs-bridge", role: "obs-bridge" };
  }
  return null;
}

export async function resolvePrincipal(
  c: Context,
  config: ServerConfig,
  revocations?: SessionRevocationStore,
): Promise<AuthPrincipal | null> {
  const apiKey = c.req.header("x-api-key");
  if (apiKey !== undefined) {
    return authenticateApiKey(config, apiKey);
  }
  const session = await getWebSession(c, config, revocations);
  if (session) {
    return { kind: "web", role: session.role, sid: session.sid };
  }
  return null;
}

export function generateShortId(): string {
  return crypto.randomBytes(3).toString("hex");
}

export function identityForPrincipal(principal: AuthPrincipal): {
  identity: string;
  role: AnyRole;
  canPublish: boolean;
} {
  switch (principal.kind) {
    case "venue":
      return {
        identity: principal.venueId,
        role: "venue",
        canPublish: true,
      };
    case "obs-bridge":
      return {
        identity: `obs-bridge-${generateShortId()}`,
        role: "obs-bridge",
        canPublish: false,
      };
    case "web":
      if (principal.role === "orchestrator") {
        return {
          identity: `orch-${generateShortId()}`,
          role: "orchestrator",
          canPublish: false,
        };
      }
      return {
        identity: `view-${generateShortId()}`,
        role: "viewer",
        canPublish: false,
      };
  }
}
