// Builds the graphpg-worker board into crates/graphpg-ui/assets/worker, which that crate embeds.
//
//   node build.mjs           one build
//   node build.mjs --watch   rebuild when src/ changes (a debug graphpg-worker reads the files
//                            from disk, so reloading the page is enough)
//
// As for GraphiQL (packages/graphiql-ui), files are written gzip-compressed only and
// `manifest.json.gz` last, so its presence means the directory is complete.
import { mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { basename, dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";
import esbuild from "esbuild";

const root = dirname(fileURLToPath(import.meta.url));
const outDir = resolve(root, "../../crates/graphpg-ui/assets/worker");
const watch = process.argv.includes("--watch");

// Every URL is relative, so that a proxy can serve the board below a path of its own
const page = (script, style) => `<!doctype html>
<html lang="en">
  <head>
    <meta charset="UTF-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1.0" />
    <meta name="color-scheme" content="light dark" />
    <meta http-equiv="Content-Security-Policy" content="default-src 'self'" />
    <title>graphpg worker</title>
    <link rel="icon" type="image/svg+xml" href="ui/logo.svg" />
    <link rel="stylesheet" href="ui/${style}" />
  </head>
  <body>
    <div id="app"></div>
    <script type="module" src="ui/${script}"></script>
  </body>
</html>
`;

function publish({ outputFiles, metafile }) {
  const files = new Map(outputFiles.map((f) => [f.path.slice(outDir.length + 1), Buffer.from(f.contents)]));
  // The page loads the entry, which loads the chunks it needs
  const { outputs } = metafile;
  const entry = Object.keys(outputs).find((path) => outputs[path].entryPoint?.endsWith("src/app.jsx"));
  const script = entry && basename(entry);
  const style = [...files.keys()].find((n) => /^worker\.[A-Z0-9]+\.css$/.test(n));
  if (!script || !style) {
    throw new Error(`the build has no script or no style: ${[...files.keys()].join(", ")}`);
  }
  files.set("logo.svg", readFileSync(resolve(root, "src/logo.svg")));
  files.set("index.html", Buffer.from(page(script, style)));
  files.set("manifest.json", Buffer.from(JSON.stringify([...files.keys()])));

  mkdirSync(outDir, { recursive: true });
  for (const [name, content] of files) {
    writeFileSync(resolve(outDir, `${name}.gz`), gzipSync(content, { level: 9 }));
  }
  for (const stale of readdirSync(outDir).filter((f) => !files.has(f.replace(/\.gz$/, "")))) {
    rmSync(resolve(outDir, stale), { force: true });
  }
  console.log(`worker-ui: ${files.size} files (gzip) in ${outDir}`);
}

const options = {
  entryPoints: { worker: resolve(root, "src/app.jsx") },
  entryNames: "worker.[hash]",
  chunkNames: "worker.[hash]",
  splitting: true,
  metafile: true,
  bundle: true,
  minify: true,
  format: "esm",
  target: "es2022",
  jsx: "automatic",
  outdir: outDir,
  write: false,
  legalComments: "linked",
  define: { "process.env.NODE_ENV": '"production"' },
};

if (watch) {
  const onEnd = (result) => {
    if (result.errors.length === 0) publish(result);
  };
  const plugins = [{ name: "publish", setup: (build) => build.onEnd(onEnd) }];
  const context = await esbuild.context({ ...options, plugins });
  await context.watch();
  console.log("worker-ui: watching src/ for changes");
} else {
  publish(await esbuild.build(options));
}
