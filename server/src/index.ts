import fs from "node:fs";
import path from "node:path";
import { serve } from "@hono/node-server";
import { serveStatic } from "@hono/node-server/serve-static";
import { Hono } from "hono";
import { loadConfig, type ServerConfig } from "./config.js";
import { RealLiveKitService, type LiveKitService } from "./livekit.js";
import { createApiRoutes, type RouteStateHolder } from "./routes.js";

export function createApp(
  config: ServerConfig,
  livekit: LiveKitService,
  stateHolder?: RouteStateHolder,
): Hono {
  const app = new Hono();

  app.route("/api", createApiRoutes(config, livekit, stateHolder));

  // Static hosting for compiled Vue 3 SPA
  const distDir = path.resolve(process.cwd(), config.webDistDir);
  if (fs.existsSync(distDir)) {
    const relativeDist = path.relative(process.cwd(), distDir) || ".";
    app.use(
      "/*",
      serveStatic({
        root: relativeDist,
        rewriteRequestPath: (p) => (p.startsWith("/api/") ? "" : p),
      }),
    );

    const indexPath = path.join(distDir, "index.html");
    app.get("*", (c) => {
      if (c.req.path.startsWith("/api/")) {
        return c.json({ error: "Not found" }, 404);
      }
      if (fs.existsSync(indexPath)) {
        const html = fs.readFileSync(indexPath, "utf8");
        return c.html(html);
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

  serve(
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
}
