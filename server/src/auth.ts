import crypto from "node:crypto";
import type { Context } from "hono";
import { deleteCookie, getSignedCookie, setSignedCookie } from "hono/cookie";
import type { AnyRole, ServerConfig, WebRole } from "./config.js";

export const SESSION_COOKIE_NAME = "conf_session";
const SESSION_MAX_AGE_SECONDS = 60 * 60 * 24; // 24 hours

export interface SessionIdentity {
  role: WebRole;
}

export type AuthPrincipal =
  | { kind: "web"; role: WebRole }
  | { kind: "venue"; role: "venue"; venueId: string }
  | { kind: "obs-bridge"; role: "obs-bridge" };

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
): Promise<void> {
  const payload = JSON.stringify({ role });
  await setSignedCookie(c, SESSION_COOKIE_NAME, payload, config.cookieSecret, {
    httpOnly: true,
    sameSite: "Lax",
    secure: config.isProduction,
    path: "/",
    maxAge: SESSION_MAX_AGE_SECONDS,
  });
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
): Promise<SessionIdentity | null> {
  const raw = await getSignedCookie(c, config.cookieSecret, SESSION_COOKIE_NAME);
  if (!raw || typeof raw !== "string") return null;
  try {
    const parsed = JSON.parse(raw) as Partial<SessionIdentity>;
    if (parsed.role === "orchestrator" || parsed.role === "viewer") {
      return { role: parsed.role };
    }
    return null;
  } catch {
    return null;
  }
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
): Promise<AuthPrincipal | null> {
  const apiKey = c.req.header("x-api-key");
  if (apiKey !== undefined) {
    return authenticateApiKey(config, apiKey);
  }
  const session = await getWebSession(c, config);
  if (session) {
    return { kind: "web", role: session.role };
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
