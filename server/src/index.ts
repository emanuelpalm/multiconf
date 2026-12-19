import fs from "node:fs";
import path from "node:path";
import { serve } from "@hono/node-server";
import { serveStatic } from "@hono/node-server/serve-static";
import { Hono } from "hono";
import { loadConfig, type ServerConfig } from "./config.js";
import { RealLiveKitService, type LiveKitService } from "./livekit.js";
import {
  createApiRoutes,
  type ApiRouteOptions,
  type RouteStateHolder,
} from "./routes.js";

function isApiPath(reqPath: string): boolean {
  return reqPath === "/api" || reqPath.startsWith("/api/");
}

export function createApp(
  config: ServerConfig,
  livekit: LiveKitService,
  stateHolder?: RouteStateHolder,
  routeOptions?: ApiRouteOptions,
): Hono {
  const app = new Hono();

  app.route("/api", createApiRoutes(config, livekit, stateHolder, routeOptions));

  // Ensure unknown /api/* requests always receive JSON 404 rather than falling
  // through to SPA static hosting.
  app.all("/api", (c) => c.json({ error: "Not found" }, 404));
  app.all("/api/*", (c) => c.json({ error: "Not found" }, 404));

  // Static hosting for compiled Vue 3 SPA
  const distDir = path.resolve(process.cwd(), config.webDistDir);
  if (fs.existsSync(distDir)) {
    const relativeDist = path.relative(process.cwd(), distDir) || ".";
    const staticMiddleware = serveStatic({ root: relativeDist });
    app.use("/*", async (c, next) => {
      if (isApiPath(c.req.path)) {
        return next();
      }
      return staticMiddleware(c, next);
    });

    const indexPath = path.join(distDir, "index.html");
    const cachedIndexHtml = fs.existsSync(indexPath)
      ? fs.readFileSync(indexPath, "utf8")
      : null;

    app.get("*", (c) => {
      if (isApiPath(c.req.path)) {
        return c.json({ error: "Not found" }, 404);
      }
      if (cachedIndexHtml !== null) {
        return c.html(cachedIndexHtml);
      }
      return c.text("SPA index.html not found", 404);
    });
  } else {
    app.get("/", (c) =>
      c.json({
        service: "conf-bridge-control-server",
        ok: true,
        note: "Frontend build not found at " + distDir,
      }),
    );
  }

  return app;
}

const isMain =
  process.argv[1] &&
  path.resolve(process.argv[1]).endsWith(path.join("dist", "index.js"));
const isTsxMain =
  process.argv[1] &&
  path.resolve(process.argv[1]).endsWith(path.join("src", "index.ts"));

if (isMain || isTsxMain) {
  const config = loadConfig();
  const livekit = new RealLiveKitService(config);
  const app = createApp(config, livekit);

  const server = serve(
    {
      fetch: app.fetch,
      hostname: config.host,
      port: config.port,
    },
    (info) => {
      console.log(
        `[conf-bridge-server] Listening on http://${info.address}:${info.port} (room=${config.roomName}, venues=${config.venues.join(",")}, prod=${config.isProduction})`,
      );
    },
  );

  let shuttingDown = false;
  const shutdown = (signal: string) => {
    if (shuttingDown) return;
    shuttingDown = true;
    console.log(`[conf-bridge-server] Received ${signal}, shutting down gracefully...`);
    server.close((err) => {
      if (err) {
        console.error("[conf-bridge-server] Shutdown error:", err);
        process.exit(1);
      }
      process.exit(0);
    });
  };

  process.on("SIGINT", () => shutdown("SIGINT"));
  process.on("SIGTERM", () => shutdown("SIGTERM"));
}
