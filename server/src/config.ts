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

export function loadConfig(env: NodeJS.ProcessEnv = process.env): ServerConfig {
  const isProduction = env.NODE_ENV === "production";
  const venues = parseVenues(env.VENUES);
  const venueKeys = parseVenueKeys(env, venues);

  const livekitUrl = env.LIVEKIT_URL?.trim() || "http://127.0.0.1:7880";
  const publicLivekitUrl =
    env.PUBLIC_LIVEKIT_URL?.trim() ||
    livekitUrl.replace(/^http:/, "ws:").replace(/^https:/, "wss:");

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
    if (venueKeys.size === 0) missing.push("VENUE_A_KEY/VENUE_B_KEY or VENUE_KEYS");
    if (missing.length > 0) {
      throw new Error(
        `Missing required production environment variables: ${missing.join(", ")}`,
      );
    }
  }

  return {
    host: env.HOST?.trim() || "0.0.0.0",
    port: Number.parseInt(env.PORT ?? "3000", 10),
    isProduction,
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
