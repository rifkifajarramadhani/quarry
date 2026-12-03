// Bundles the extension host code and the results webview with esbuild.
//
//   node scripts/build.mjs               both bundles
//   node scripts/build.mjs --extension   extension host only
//   node scripts/build.mjs --webview     webview only
//
// Bundles are minified unless --dev is passed.
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const args = new Set(process.argv.slice(2));
const only = args.has("--extension") ? "extension" : args.has("--webview") ? "webview" : "all";
const dev = args.has("--dev");

const common = {
  bundle: true,
  minify: !dev,
  sourcemap: dev ? "inline" : false,
  logLevel: "warning",
  legalComments: "eof",
};

const jobs = [];
if (only !== "webview") {
  jobs.push(
    build({
      ...common,
      entryPoints: [join(root, "src/extension.ts")],
      outfile: join(root, "dist/extension.js"),
      platform: "node",
      format: "cjs",
      target: "node20",
      external: ["vscode"],
    }),
  );
}
const WEBVIEW_SURFACES = [
  { name: "grid", entry: "webview-grid/src/main.tsx" },
  { name: "connection", entry: "webview-grid/src/entries/connection.tsx" },
  { name: "table-view", entry: "webview-grid/src/entries/table-view.tsx" },
  { name: "table-designer", entry: "webview-grid/src/entries/table-designer.tsx" },
  { name: "ops", entry: "webview-grid/src/entries/ops.tsx" },
];

if (only !== "extension") {
  for (const surface of WEBVIEW_SURFACES) {
    jobs.push(
      build({
        ...common,
        entryPoints: [join(root, surface.entry)],
        outfile: join(root, `dist/webview/${surface.name}.js`),
        platform: "browser",
        format: "iife",
        target: "es2022",
        jsx: "automatic",
        define: { "process.env.NODE_ENV": dev ? '"development"' : '"production"' },
      }),
    );
  }
}
await Promise.all(jobs);
