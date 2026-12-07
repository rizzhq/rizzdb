import { build } from "vite";
import { resolve, dirname } from "node:path";
import { fileURLToPath } from "node:url";
import { renameSync, rmSync, existsSync } from "node:fs";

const root = dirname(fileURLToPath(import.meta.url));

async function buildBundle(name, entry, outDir) {
  await build({
    root,
    configFile: false,
    logLevel: "info",
    esbuild: {
      jsx: "automatic",
      jsxImportSource: "preact",
    },
    define: {
      "process.env.NODE_ENV": JSON.stringify("production"),
    },
    build: {
      outDir,
      emptyOutDir: false,
      sourcemap: false,
      cssCodeSplit: false,
      minify: "esbuild",
      lib: {
        entry: resolve(root, entry),
        name,
        formats: ["iife"],
        fileName: () => "app.js",
      },
      rollupOptions: {
        output: {
          assetFileNames: (assetInfo) => {
            if (assetInfo.names?.some((n) => n.endsWith(".css")) || assetInfo.name?.endsWith(".css")) {
              return "styles.css";
            }
            return "[name][extname]";
          },
        },
      },
    },
  });

  // Normalize Vite's default style.css name if emitted.
  const altCss = resolve(outDir, "style.css");
  const targetCss = resolve(outDir, "styles.css");
  if (existsSync(altCss)) {
    if (existsSync(targetCss)) rmSync(targetCss);
    renameSync(altCss, targetCss);
  }
}

await buildBundle(
  "RizzShopApp",
  "src/entries/shop.tsx",
  resolve(root, "../crates/rizzdb-demo-shop/assets"),
);

await buildBundle(
  "RizzOtelApp",
  "src/entries/otel.tsx",
  resolve(root, "../crates/rizzdb-otel/assets"),
);
