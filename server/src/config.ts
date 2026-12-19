export type WebRole = "orchestrator" | "viewer";
export type ClientRole = "venue" | "obs-bridge";
export type AnyRole = WebRole | ClientRole;

export interface RoutingState {
  activeVenue: string;
  autoMuteReceivingVenue: boolean;
  updatedAt: number;
}

export interface ServerConfig {
  host: string;
  port: number;
  isProduction: boolean;
  /** Optional explicit origin (e.g. "https://app.yourdomain.com") allowed for cookie-authed mutations */
  appOrigin?: string;
  roomName: string;
  venues: string[];
  livekitUrl: string;
  publicLivekitUrl: string;
  livekitApiKey: string;
  livekitApiSecret: string;
  cookieSecret: string;
  orchestratorPass: string;
  viewerPass: string;
  /** Maps venueId (e.g. "venue-a") -> API key */
  venueKeys: Map<string, string>;
  obsKey: string;
  /** Path to compiled web SPA dist directory */
  webDistDir: string;
}

export function parseVenues(raw: string | undefined): string[] {
  const list = (raw ?? "venue-a,venue-b")
    .split(",")
    .map((s) => s.trim())
    .filter((s) => s.length > 0 && s !== "none");
  if (list.length === 0) {
    throw new Error("VENUES must contain at least one valid venue identifier");
  }
  return Array.from(new Set(list));
}

export function parseVenueKeys(
  env: NodeJS.ProcessEnv,
  venues: string[],
): Map<string, string> {
  const map = new Map<string, string>();

  // Optional explicit N-venue mapping: VENUE_KEYS="venue-a=key1,venue-b=key2"
  if (env.VENUE_KEYS && env.VENUE_KEYS.trim().length > 0) {
    for (const pair of env.VENUE_KEYS.split(",")) {
      const idx = pair.indexOf("=");
      if (idx === -1) continue;
      const venueId = pair.slice(0, idx).trim();
      const key = pair.slice(idx + 1).trim();
      if (venueId && key && venues.includes(venueId)) {
        map.set(venueId, key);
      }
    }
  }

  // Per-venue env var convention: venue-a -> VENUE_A_KEY, venue-b -> VENUE_B_KEY, etc.
  for (const venueId of venues) {
    if (map.has(venueId)) continue;
    const envName = `${venueId.toUpperCase().replace(/[^A-Z0-9]+/g, "_")}_KEY`;
    const key = env[envName]?.trim();
    if (key) {
      map.set(venueId, key);
    }
  }

  return map;
}

export function parsePort(raw: string | undefined): number {
  const trimmed = raw?.trim();
  if (!trimmed) return 3000;
  if (!/^\d+$/.test(trimmed)) {
    throw new Error(`Invalid PORT "${raw}": must be an integer between 0 and 65535`);
  }
  const port = Number.parseInt(trimmed, 10);
  if (!Number.isInteger(port) || port < 0 || port > 65535) {
    throw new Error(`Invalid PORT "${raw}": must be an integer between 0 and 65535`);
  }
  return port;
}

function isPlaceholderSecret(val: string): boolean {
  return val.toLowerCase().startsWith("change-me");
}

export function loadConfig(env: NodeJS.ProcessEnv = process.env): ServerConfig {
  const isProduction = env.NODE_ENV === "production";
  const venues = parseVenues(env.VENUES);
  const venueKeys = parseVenueKeys(env, venues);
  const port = parsePort(env.PORT);

  const livekitUrl = env.LIVEKIT_URL?.trim() || "http://127.0.0.1:7880";
  const publicLivekitUrl =
    env.PUBLIC_LIVEKIT_URL?.trim() ||
    livekitUrl.replace(/^http:/, "ws:").replace(/^https:/, "wss:");
  const appOrigin = env.APP_ORIGIN?.trim() || undefined;

  const livekitApiKey = env.LIVEKIT_API_KEY?.trim() || (isProduction ? "" : "devkey");
  const livekitApiSecret =
    env.LIVEKIT_API_SECRET?.trim() || (isProduction ? "" : "secret");
  const cookieSecret =
    env.COOKIE_SECRET?.trim() ||
    (isProduction ? "" : "dev-cookie-secret-not-for-production-use");
  const orchestratorPass =
    env.ORCHESTRATOR_PASS?.trim() || (isProduction ? "" : "admin");
  const viewerPass = env.VIEWER_PASS?.trim() || (isProduction ? "" : "view");
  const obsKey = env.OBS_KEY?.trim() || (isProduction ? "" : "obs-dev-key");

  if (!isProduction) {
    for (const venueId of venues) {
      if (!venueKeys.has(venueId)) {
        venueKeys.set(venueId, `${venueId}-dev-key`);
      }
    }
  }

  if (isProduction) {
    const missing: string[] = [];
    if (!livekitApiKey) missing.push("LIVEKIT_API_KEY");
    if (!livekitApiSecret) missing.push("LIVEKIT_API_SECRET");
    if (!cookieSecret) missing.push("COOKIE_SECRET");
    if (!orchestratorPass) missing.push("ORCHESTRATOR_PASS");
    if (!viewerPass) missing.push("VIEWER_PASS");
    if (!obsKey) missing.push("OBS_KEY");

    for (const venueId of venues) {
      if (!venueKeys.has(venueId)) {
        const envName = `${venueId.toUpperCase().replace(/[^A-Z0-9]+/g, "_")}_KEY`;
        missing.push(`${envName} (or VENUE_KEYS entry for "${venueId}")`);
      }
    }
    if (missing.length > 0) {
      throw new Error(
        `Missing required production environment variables: ${missing.join(", ")}`,
      );
    }

    const errors: string[] = [];
    if (cookieSecret.length < 32) {
      errors.push("COOKIE_SECRET must be at least 32 characters in production");
    }
    if (livekitApiSecret.length < 32) {
      errors.push("LIVEKIT_API_SECRET must be at least 32 characters in production");
    }
    if (orchestratorPass === viewerPass) {
      errors.push("ORCHESTRATOR_PASS and VIEWER_PASS must be distinct in production");
    }
    const secretsToCheck: Array<[string, string]> = [
      ["LIVEKIT_API_KEY", livekitApiKey],
      ["LIVEKIT_API_SECRET", livekitApiSecret],
      ["COOKIE_SECRET", cookieSecret],
      ["ORCHESTRATOR_PASS", orchestratorPass],
      ["VIEWER_PASS", viewerPass],
      ["OBS_KEY", obsKey],
      ...Array.from(venueKeys.entries()).map(
        ([v, k]): [string, string] => [`venue key (${v})`, k],
      ),
    ];
    for (const [label, value] of secretsToCheck) {
      if (isPlaceholderSecret(value)) {
        errors.push(`${label} must not use a "change-me*" placeholder in production`);
      }
    }
    if (errors.length > 0) {
      throw new Error(`Invalid production configuration: ${errors.join("; ")}`);
    }
  }

  return {
    host: env.HOST?.trim() || "0.0.0.0",
    port,
    isProduction,
    appOrigin,
    roomName: env.ROOM_NAME?.trim() || "conference-main",
    venues,
    livekitUrl,
    publicLivekitUrl,
    livekitApiKey,
    livekitApiSecret,
    cookieSecret,
    orchestratorPass,
    viewerPass,
    venueKeys,
    obsKey,
    webDistDir: env.WEB_DIST_DIR?.trim() || "../web/dist",
  };
}
